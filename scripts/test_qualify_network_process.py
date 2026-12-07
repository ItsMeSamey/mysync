"""Disposable direct-child regressions; no namespaces, network or user profiles."""
import ast
import os
from pathlib import Path
import queue
import select
import signal
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import unittest
from unittest.mock import patch

from qualify_network_process import Child, Processes, WORKER_COMPLETION_FIELDS, worker_completed


class ProcessBounds(unittest.TestCase):
    closed_children = []

    def setUp(self):
        self.runtime = Processes(matrix_seconds=4, cleanup_seconds=1, command_seconds=.15)

    def tearDown(self):
        # Tests that inject cleanup failure restore the real operation first.
        unresolved = self.runtime.close_all()
        self.assertEqual(unresolved, [])
        for child in self.runtime.children:
            self.assertIsNotNone(child.actual_wait)
            self.assertIsNone(child.pidfd)
            self.closed_children.append(child.record())
            for pipe in (child.proc.stdin, child.proc.stdout, child.proc.stderr):
                if pipe is not None:
                    pipe.close()

    def spawn(self, program):
        return self.runtime.spawn([sys.executable, '-u', '-c', program],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True)

    def ready(self, child):
        readable, _, _ = select.select([child.proc.stdout], [], [], 2)
        self.assertTrue(readable, 'disposable child did not become ready')
        self.assertEqual(child.proc.stdout.readline().strip(), 'ready')

    def test_normal_command_records_actual_wait_without_signals(self):
        self.assertEqual(self.runtime.run([sys.executable, '-c', 'print(42)']), '42\n')
        child = self.runtime.children[0]
        self.assertEqual(child.actual_wait, 0)
        self.assertEqual(child.signals, [])

    def test_command_hang_and_output_are_bounded_and_reaped(self):
        program = 'import signal,sys,time; signal.signal(signal.SIGTERM,signal.SIG_IGN); sys.stdout.write("x"*262144); sys.stdout.flush(); time.sleep(30)'
        started = time.monotonic()
        with self.assertRaises(subprocess.TimeoutExpired):
            self.runtime.run([sys.executable, '-u', '-c', program])
        child = self.runtime.children[0]
        self.assertLess(time.monotonic() - started, 2.5)
        self.assertEqual(child.actual_wait, -signal.SIGKILL)
        self.assertEqual(child.signals, [signal.SIGTERM, signal.SIGKILL])

    def test_blocked_stdin_cannot_escape_deadline(self):
        child = self.spawn('import time; print("ready",flush=True); time.sleep(30)')
        self.ready(child)
        started = time.monotonic()
        with self.assertRaises(TimeoutError):
            self.runtime.send(child, 'x' * (1024 * 1024), seconds=.1)
        self.assertLess(time.monotonic() - started, .8)
        child.finish(self.runtime.begin_cleanup(), wait=0, terminate=.3, kill=.3)
        self.assertEqual(child.actual_wait, -signal.SIGTERM)

    def test_reply_wait_uses_remaining_whole_matrix_budget(self):
        runtime = Processes(matrix_seconds=.1)
        started = time.monotonic()
        with self.assertRaises(TimeoutError):
            runtime.receive(queue.Queue(), 130)
        self.assertLess(time.monotonic() - started, .8)
        with self.assertRaises(TimeoutError):
            runtime.spawn([sys.executable, '-c', 'pass'])
        self.assertEqual(runtime.children, [])

    def test_post_spawn_observation_failure_retains_owned_child(self):
        with patch.object(Child, 'bind', side_effect=OSError('injected observation failure')):
            with self.assertRaisesRegex(OSError, 'injected'):
                self.spawn('import time; time.sleep(30)')
        self.assertEqual(len(self.runtime.children), 1)
        child = self.runtime.children[0]
        self.assertIsNone(child.actual_wait)
        child.finish(self.runtime.begin_cleanup(), wait=0, terminate=.3, kill=.3)
        self.assertIsNotNone(child.actual_wait)
        self.assertIsNotNone(child.start_ticks)

    def test_actual_until_budget_reaches_nested_worker_reply(self):
        tree = ast.parse(Path(__file__).with_name('qualify-network.py').read_text())
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'until')
        namespace = {'processes': self.runtime, 'time': time}
        exec(compile(ast.Module(body=[function], type_ignores=[]), '<actual-candidate-until>', 'exec'), namespace)
        started = time.monotonic()
        with self.assertRaises(TimeoutError):
            namespace['until'](lambda: self.runtime.receive(queue.Queue(), 130), 'nested reply', seconds=.08)
        self.assertLess(time.monotonic() - started, .6)
        self.assertEqual(self.runtime.scopes, [])
        # Expiration of this local check does not replace the outer deadline.
        self.assertGreater(self.runtime.budget().remaining(), 1)

    def test_cleanup_diagnostics_leave_time_for_actual_child_wait(self):
        child = self.spawn('import time; print("ready",flush=True); time.sleep(30)')
        self.ready(child)
        self.runtime.deadline.end = time.monotonic() - 1
        self.runtime.cleanup_seconds = .8
        self.runtime.begin_cleanup()
        self.runtime.begin_diagnostics()
        try:
            with self.assertRaises(TimeoutError):
                self.runtime.receive(queue.Queue(), 130)
        finally:
            self.runtime.end_diagnostics()
        self.assertGreater(self.runtime.cleanup_budget().remaining(), .45)
        child.finish(self.runtime.cleanup_budget(), wait=0, terminate=.2, kill=.2)
        self.assertEqual(child.actual_wait, -signal.SIGTERM)

    def test_signal_failure_cannot_claim_closure_or_discard_pidfd(self):
        child = self.spawn('import time; print("ready",flush=True); time.sleep(30)')
        self.ready(child)
        with patch('qualify_network_process.signal.pidfd_send_signal', side_effect=OSError('injected signal failure')):
            with self.assertRaisesRegex(OSError, 'injected'):
                child.finish(self.runtime.begin_cleanup(), wait=0, terminate=.1, kill=.1)
        self.assertIsNone(child.actual_wait)
        self.assertIsNotNone(child.pidfd)
        self.assertIsNone(child.proc.poll())
        self.assertIn(child, self.runtime.children)
        child.finish(self.runtime.cleanup_budget(), wait=0, terminate=.3, kill=.3)
        self.assertEqual(child.actual_wait, -signal.SIGTERM)

    def test_recovered_command_failure_does_not_start_final_cleanup_clock(self):
        child = self.spawn('import time; print("ready",flush=True); time.sleep(30)')
        self.ready(child)
        with self.assertRaises(RuntimeError):
            self.runtime.run([sys.executable, '-c', 'raise SystemExit(7)'])
        self.assertIsNone(self.runtime.cleanup_deadline)
        self.assertEqual(self.runtime.children[-1].actual_wait, 7)
        self.runtime.deadline.end = time.monotonic() - 100
        self.runtime.begin_cleanup()
        self.runtime.begin_diagnostics()
        self.assertGreater(self.runtime.budget().remaining(), .1)
        self.runtime.end_diagnostics()
        child.finish(self.runtime.cleanup_budget(), wait=0, terminate=.3, kill=.3)
        self.assertEqual(child.actual_wait, -signal.SIGTERM)

    def test_actual_finally_closes_child_when_diagnostic_setup_fails(self):
        child = self.spawn('import time; print("ready",flush=True); time.sleep(30)')
        self.ready(child)
        tree = ast.parse(Path(__file__).with_name('qualify-network.py').read_text())
        finalizer = next(node.finalbody for node in tree.body if isinstance(node, ast.Try) and node.finalbody)
        with tempfile.TemporaryDirectory() as folder:
            namespace = {'processes': self.runtime, 'workers': [], 'MODE': 'routed',
                         'RUN': Path(folder), 'results': [], 'capture': None,
                         'capture_error': None, 'traceback': traceback, 'json': __import__('json')}
            with patch.object(self.runtime, 'begin_diagnostics', side_effect=OSError('injected diagnostic setup failure')):
                exec(compile(ast.Module(body=finalizer, type_ignores=[]), '<actual-candidate-finally>', 'exec'), namespace)
            self.assertIsNotNone(child.actual_wait)
            self.assertIsNone(child.pidfd)
            self.assertTrue((Path(folder) / 'owned-processes.json').is_file())
            self.assertTrue(any(not item['passed'] for item in namespace['results']))

    def test_live_reader_keeps_log_open_and_reports_failure(self):
        tree = ast.parse(Path(__file__).with_name('qualify-network.py').read_text())
        classes = [node for node in tree.body if isinstance(node, ast.ClassDef) and node.name in ('Worker', 'Relay')]
        namespace = {'processes': self.runtime, 'results': [], 'Path': Path}
        exec(compile(ast.Module(body=classes, type_ignores=[]), '<actual-candidate-classes>', 'exec'), namespace)
        for name in ('Worker', 'Relay'):
            with self.subTest(name=name):
                child = self.spawn('pass')
                child.wait(2)
                release = threading.Event()
                thread = threading.Thread(target=release.wait)
                thread.start()
                log = tempfile.TemporaryFile(mode='w+')
                obj = object.__new__(namespace[name])
                obj.owner, obj.proc, obj.thread, obj.log, obj.name = child, child.proc, thread, log, name
                # A short remaining budget makes a real unfinished writer visible.
                self.runtime.cleanup_deadline = None
                self.runtime.cleanup_seconds = .08
                self.runtime.begin_cleanup()
                try:
                    with self.assertRaisesRegex(RuntimeError, 'log reader did not join'):
                        obj.close()
                    self.assertFalse(log.closed)
                    self.assertTrue(thread.is_alive())
                finally:
                    release.set()
                    thread.join(1)
                    log.close()
                    self.runtime.cleanup_deadline = None
                    self.runtime.cleanup_seconds = 1


class WorkerCompletionEvidence(unittest.TestCase):
    def log(self, record, summary='test result: ok. 1 passed; 0 failed;'):
        import json
        return 'QA ' + json.dumps(record) + '\n' + summary + '\n'

    def test_all_owned_receipts_and_test_exit_required(self):
        receipt = dict.fromkeys(WORKER_COMPLETION_FIELDS, True)
        self.assertTrue(worker_completed(self.log(receipt), 0))
        for field in WORKER_COMPLETION_FIELDS:
            with self.subTest(field=field):
                incomplete = {key: value for key, value in receipt.items() if key != field}
                self.assertFalse(worker_completed(self.log(incomplete), 0))
                self.assertFalse(worker_completed(self.log({**receipt, field: 1}), 0))
        self.assertFalse(worker_completed(self.log(receipt), -signal.SIGKILL))
        self.assertFalse(worker_completed(self.log(receipt, summary=''), 0))

    def test_old_drop_only_or_duplicate_marker_never_qualifies(self):
        self.assertFalse(worker_completed(self.log({'complete': True}), 0))
        log = self.log(dict.fromkeys(WORKER_COMPLETION_FIELDS, True))
        self.assertFalse(worker_completed(log + log, 0))
        self.assertFalse(worker_completed('QA {not-json}\n' + log, 0))

    def test_non_whitespace_json_suffix_rejected(self):
        log = self.log(dict.fromkeys(WORKER_COMPLETION_FIELDS, True))
        record, summary = log.split('\n', 1)
        for suffix in (' trailing', ' {}', ' # annotation', '\tfalse'):
            with self.subTest(suffix=suffix):
                self.assertFalse(worker_completed(record + suffix + '\n' + summary, 0))
        self.assertFalse(worker_completed('QA {"ok":true} trailing\n' + log, 0))
        self.assertTrue(worker_completed(record + ' \t\r\n' + summary, 0))


if __name__ == '__main__':
    unittest.main(verbosity=2)
