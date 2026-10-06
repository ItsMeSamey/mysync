import hashlib
import json
import unittest
from unittest.mock import patch

import evidence_projection as p

PUBLIC = "ab" * 32
SEED = "cd" * 32
TOKEN = "ef" * 32


def encoded(value):
    return json.dumps(value, separators=(",", ":")).encode()


def qa(value):
    return b"QA " + encoded(value) + b"\n"


def status():
    return {
        "peers": [PUBLIC],
        "connections": [{"key": PUBLIC, "generation": 1, "closing": False, "queued": 0}],
        "routes": [{"key": PUBLIC, "connected": True, "remote": "198.18.0.250:49738"}],
        "tracked": 1,
        "peer_details": [{"key": PUBLIC, "attempts": 2, "priority": "High", "queued": False,
                          "connecting": False, "client": True, "proven": True, "explicit": True,
                          "waiting": False, "force_relaying": False}],
        "forced": 0, "tasks": 32, "fds": 40,
    }


class ProjectionTests(unittest.TestCase):
    def unpack(self, function, raw):
        output, metadata = function(raw)
        value = json.loads(output)
        self.assertEqual(metadata["source_sha256"], hashlib.sha256(raw).hexdigest())
        self.assertEqual(metadata["source_bytes"], len(raw))
        self.assertEqual(metadata["projected_sha256"], hashlib.sha256(output).hexdigest())
        self.assertEqual(metadata["projected_bytes"], len(output))
        self.assertFalse(metadata["qualification_success_inferred"])
        self.assertNotIn("status", metadata)
        self.assertEqual(value["metadata"], {k: v for k, v in metadata.items()
                                           if k not in ("projected_sha256", "projected_bytes")})
        return output, metadata, value

    def test_worker_ready_prefixed_by_libtest_and_complete(self):
        ready = {"ready": True, "key": PUBLIC, "tcp_port": 1, "udp_port": 2, "dht_port": 3}
        raw = ("test " + p.TEST + " ... ").encode() + qa(ready)
        raw += qa({"complete": True})
        raw += b"test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 162 filtered out; finished in 6.85s\n"
        _, meta, value = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["completion_markers"],
                         {"qa_complete": 1, "rust_one_test_passed": 1, "rust_one_test_failed": 0})
        self.assertEqual([r["kind"] for r in value["records"]],
                         ["qa_ready", "qa_complete", "rust_one_test_result"])

    def test_source_status_fields_and_public_keys_survive(self):
        raw = qa({"ok": status()})
        output, meta, value = self.unpack(p.project_private_worker, raw)
        self.assertIn(PUBLIC.encode(), output)
        self.assertEqual(value["records"][0]["value"], status())
        self.assertEqual(meta["omitted_lines"], 0)

    def test_status_accepts_numeric_addresses_only(self):
        fixture = status()
        fixture["routes"][0]["remote"] = "[2001:db8::1]:1234"
        self.assertEqual(self.unpack(p.project_private_worker, qa({"ok": fixture}))[1]["retained_records"], 1)
        for remote in ("secret-token.invalid:1234", "[fe80::1%credential]:123", "127.0.0.1:65536"):
            fixture["routes"][0]["remote"] = remote
            output, meta, _ = self.unpack(p.project_private_worker, qa({"ok": fixture}))
            self.assertEqual(meta["retained_records"], 0)
            self.assertNotIn(remote.encode(), output)

    def test_seeds_tokens_generic_sdk_trace_and_errors_are_omitted(self):
        raw = ("TRACE private seed=" + SEED + " token=" + TOKEN + "\n").encode()
        raw += qa({"ok": {"type": "device_invite", "data": {"seed": SEED, "token": TOKEN}}})
        raw += qa({"error": TOKEN})
        raw += ("panic: " + SEED + "\n").encode()
        output, meta, _ = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["retained_records"], 0)
        self.assertEqual(meta["omitted_lines"], 4)
        self.assertNotIn(SEED.encode(), output)
        self.assertNotIn(TOKEN.encode(), output)

    def test_unknown_status_field_rejects_whole_object(self):
        fixture = status()
        fixture["token"] = TOKEN
        output, meta, _ = self.unpack(p.project_private_worker, qa({"ok": fixture}))
        self.assertEqual(meta["retained_records"], 0)
        self.assertNotIn(TOKEN.encode(), output)

    def test_bool_cannot_masquerade_as_port_and_schema_cannot_masquerade_as_status(self):
        raw = qa({"ready": True, "key": PUBLIC, "tcp_port": True, "udp_port": 2, "dht_port": 3})
        fixture = status()
        fixture["peer_details"][0]["queued"] = 1
        raw += qa({"ok": fixture})
        self.assertEqual(self.unpack(p.project_private_worker, raw)[1]["retained_records"], 0)

    def test_duplicate_keys_malformed_json_and_trailing_text_rejected(self):
        raw = b'QA {"complete":false,"complete":true}\nQA {"complete":true} trailing\nQA {\n'
        _, meta, _ = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["omitted_by_reason"], {"malformed_known": 3})
        self.assertEqual(meta["completion_markers"]["qa_complete"], 0)

    def test_missing_rust_completion_and_failure_do_not_become_pass(self):
        raw = qa({"complete": True}) + b"FAILED\n"
        raw += b"test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 162 filtered out; finished in 0.03s\n"
        _, meta, _ = self.unpack(p.project_private_worker, raw)
        self.assertEqual(meta["completion_markers"]["rust_one_test_passed"], 0)
        self.assertEqual(meta["completion_markers"]["rust_one_test_failed"], 1)
        _, partial, _ = self.unpack(p.project_private_worker, b'QA {"complete":')
        self.assertEqual(partial["retained_records"], 0)
        self.assertEqual(partial["completion_markers"]["qa_complete"], 0)

    def test_zero_or_two_test_summary_not_accepted_as_one_test(self):
        raw = b"test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 162 filtered out; finished in 0.00s\n"
        raw += b"test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 161 filtered out; finished in 0.01s\n"
        self.assertEqual(self.unpack(p.project_private_worker, raw)[1]["retained_records"], 0)

    def test_line_hashes_preserve_original_line_endings_and_invalid_utf8_is_counted(self):
        raw = b"QUIET\r\n\xff\nHOLD"
        _, meta, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual(meta["source_lines"], 3)
        self.assertEqual(meta["omitted_by_reason"], {"invalid_utf8": 1})
        self.assertEqual(value["records"][0]["source_line_sha256"], hashlib.sha256(b"QUIET\r\n").hexdigest())
        self.assertEqual(value["records"][1]["source_line"], 3)
        self.assertEqual(value["records"][1]["source_line_sha256"], hashlib.sha256(b"HOLD").hexdigest())

    def test_guard_markers_and_busy_command_credentials(self):
        command = "/opt/" + SEED + "/node --token " + TOKEN
        busy = ("BUSY pid=123 cpu=47.2% core cmd=" + command + "\n").encode()
        raw = b"HOLD\nQUIET\nCONTAMINATED\n" + busy
        output, _, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual([r.get("marker") for r in value["records"][:3]], ["HOLD", "QUIET", "CONTAMINATED"])
        record = value["records"][3]
        self.assertEqual(record["pid"], 123)
        self.assertEqual(record["cpu"], "47.2% core")
        self.assertEqual(record["executable"], "node")
        self.assertEqual(record["logged_command_sha256"], hashlib.sha256(command.encode()).hexdigest())
        self.assertEqual(record["source_line_sha256"], hashlib.sha256(busy).hexdigest())
        self.assertNotIn(SEED.encode(), output)
        self.assertNotIn(TOKEN.encode(), output)
        self.assertNotIn(command.encode(), output)

    def test_unknown_executable_is_not_echoed(self):
        command = "/opt/" + TOKEN + " --credential " + SEED
        raw = ("BUSY pid=1 cpu=new-running cmd=" + command + "\n").encode()
        output, _, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual(value["records"][0]["executable"], "unrecognized")
        self.assertNotIn(TOKEN.encode(), output)
        self.assertNotIn(SEED.encode(), output)

    def test_busy_bounds_and_malformed_markers_do_not_leak(self):
        raw = b"BUSY pid=0 cpu=1.0% core cmd=node\nBUSY pid=12 cpu=NaN cmd=secret\n"
        raw += ("BUSY pid=12 cpu=1.0% core cmd=" + "x" * 241 + "\n").encode()
        raw += b"CONTAMINATED credential\n"
        self.assertEqual(self.unpack(p.project_matrix_guard, raw)[1]["retained_records"], 0)

    def test_case_failure_and_matrix_rows_omit_error_text(self):
        rows = [{"case": "cross-network-account-connection", "passed": True},
                {"case": "file-replication-integrity", "passed": False, "error": TOKEN}]
        raw = b"PASS cross-network-account-connection\n"
        raw += ("FAIL file-replication-integrity " + TOKEN + "\n").encode()
        raw += b"MATRIX_COMPLETE routed " + encoded(rows) + b"\n"
        output, _, value = self.unpack(p.project_matrix_guard, raw)
        self.assertEqual(value["records"][1]["marker"], "FAIL")
        final = value["records"][2]["rows"]
        self.assertEqual(final[1]["error_sha256"], hashlib.sha256(TOKEN.encode()).hexdigest())
        self.assertFalse(final[1]["passed"])
        self.assertNotIn(TOKEN.encode(), output)

    def test_unknown_case_and_bad_complete_marker_not_promoted(self):
        raw = b"PASS arbitrary\nMATRIX_COMPLETE routed [{\"case\":[],\"passed\":true}]\n"
        self.assertEqual(self.unpack(p.project_matrix_guard, raw)[1]["retained_records"], 0)

    def test_results_keep_failure_exit_and_error_hash_omit_bad_rows(self):
        rows = [{"case": "cross-network-account-connection", "passed": True},
                {"case": "infrastructure", "passed": False, "error": TOKEN},
                {"case": "worker-completion-b", "passed": False, "exit_code": -15},
                {"case": "file-replication-integrity", "passed": True, "secret": SEED},
                {"case": [], "passed": True},
                {"case": "unknown", "passed": True},
                {"case": "tcp-tunnel-2MiB", "passed": 1}]
        output, meta, value = self.unpack(p.project_matrix_results, encoded(rows))
        self.assertEqual(meta["source_rows"], 7)
        self.assertEqual(meta["retained_rows"], 3)
        self.assertEqual(meta["omitted_rows"], 4)
        self.assertEqual([r["source_row"] for r in value["rows"]], [1, 2, 3])
        self.assertEqual(value["rows"][2]["exit_code"], -15)
        self.assertEqual(value["rows"][1]["error_sha256"], hashlib.sha256(TOKEN.encode()).hexdigest())
        self.assertNotIn(TOKEN.encode(), output)
        self.assertNotIn(SEED.encode(), output)

    def test_results_empty_and_duplicate_rows_are_observations_not_success(self):
        for rows in ([], [{"case": "tcp-tunnel-2MiB", "passed": True}] * 2):
            _, meta, _ = self.unpack(p.project_matrix_results, encoded(rows))
            self.assertEqual(meta["source_rows"], len(rows))
            self.assertFalse(meta["qualification_success_inferred"])

    def test_results_malformed_json_root_duplicate_fields_and_row_limit_fail_closed(self):
        for raw in (b'[{', b'{}', b'null', b'[NaN]',
                    b'[{"case":"tcp-tunnel-2MiB","passed":false,"passed":true}]',
                    encoded([{"case": "tcp-tunnel-2MiB", "passed": True}] * 33)):
            with self.subTest(raw=raw[:20]), self.assertRaises(ValueError):
                p.project_matrix_results(raw)

    def test_oversized_lines_counted_and_global_bounds_fail_closed(self):
        with patch.object(p, "MAX_LINE_BYTES", 4):
            _, meta, _ = self.unpack(p.project_matrix_guard, b"QUIET\n")
            self.assertEqual(meta["omitted_by_reason"], {"oversized_line": 1})
        with patch.object(p, "MAX_INPUT_BYTES", 4), self.assertRaises(ValueError):
            p.project_private_worker(b"12345")
        with patch.object(p, "MAX_LINES", 1), self.assertRaises(ValueError):
            p.project_matrix_guard(b"HOLD\nQUIET\n")
        with patch.object(p, "MAX_RECORDS", 1), self.assertRaises(ValueError):
            p.project_matrix_guard(b"HOLD\nQUIET\n")

    def test_type_boundary_and_determinism(self):
        for function in (p.project_private_worker, p.project_matrix_guard, p.project_matrix_results):
            with self.assertRaises(TypeError):
                function("not bytes")
        raw = b"HOLD\nQUIET\n"
        self.assertEqual(p.project_matrix_guard(raw), p.project_matrix_guard(raw))


if __name__ == "__main__":
    unittest.main()

