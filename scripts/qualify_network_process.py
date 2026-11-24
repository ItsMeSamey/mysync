"""Deadlines and exact direct-child ownership for the isolated network matrix."""
import json
import os
import queue
import select
import signal
import subprocess
import time
from contextlib import contextmanager


WORKER_COMPLETION_FIELDS = (
    'complete', 'payload_jobs_joined', 'echo_tasks_joined',
    'provider_retired', 'network_tasks_joined',
)


def worker_completed(text, exit_code):
    """Require one structured owned-completion record and actual test success."""
    if exit_code != 0 or 'test result: ok. 1 passed; 0 failed;' not in text:
        return False
    completions = []
    for line in text.splitlines():
        position = line.find('QA {')
        if position < 0:
            continue
        try:
            payload = line[position + 3:]
            record, end = json.JSONDecoder().raw_decode(payload)
        except ValueError:
            return False
        if payload[end:].strip():
            return False
        if record.get('complete') is True:
            completions.append(record)
    return len(completions) == 1 and all(
        completions[0].get(field) is True for field in WORKER_COMPLETION_FIELDS
    )


class Deadline:
    def __init__(self, seconds):
        if not 0 < seconds <= 86400:
            raise ValueError('deadline must be within (0, 86400] seconds')
        self.end = time.monotonic() + seconds

    def remaining(self, cap=None):
        remaining = self.end - time.monotonic()
        if remaining <= 0:
            raise TimeoutError('qualification deadline expired')
        return remaining if cap is None else min(remaining, cap)

    def sleep(self, seconds):
        delay = self.remaining(seconds)
        time.sleep(delay)
        self.remaining()


class Child:
    def __init__(self, proc):
        self.proc = proc
        self.pidfd = None
        self.start_ticks = None
        self.actual_wait = None
        self.signals = []
        self.errors = []

    def bind(self):
        # Popen remains unreaped while binding; pidfd is the signal identity.
        if self.pidfd is None:
            self.pidfd = os.pidfd_open(self.proc.pid)
        try:
            with open(f'/proc/{self.proc.pid}/stat', encoding='ascii') as stream:
                raw = stream.read()
            self.start_ticks = int(raw[raw.rfind(')') + 2:].split()[19])
        except FileNotFoundError:
            if self.proc.poll() is None:
                raise

    def wait(self, seconds):
        self.actual_wait = self.proc.wait(timeout=seconds)
        if self.pidfd is not None:
            os.close(self.pidfd)
            self.pidfd = None
        return self.actual_wait

    def send_signal(self, sig):
        if self.proc.poll() is not None:
            return
        if sig in self.signals:
            return
        if self.pidfd is None:
            self.bind()
        signal.pidfd_send_signal(self.pidfd, sig)
        self.signals.append(sig)

    def finish(self, deadline, *, wait=5, terminate=5, kill=5):
        # No process-group signals. An uninterruptible child is reported, not
        # declared closed or waited on forever. The registry retains its pidfd.
        stages = ((None, wait), (signal.SIGTERM, terminate), (signal.SIGKILL, kill))
        for index, (sig, seconds) in enumerate(stages):
            if self.proc.poll() is not None:
                return self.wait(0)
            if sig is not None:
                try:
                    self.send_signal(sig)
                except ProcessLookupError:
                    if self.proc.poll() is not None:
                        return self.wait(0)
                    raise
            try:
                # Preserve time for escalation and its actual wait even when
                # earlier children consumed most of the shared cleanup budget.
                available = deadline.remaining()
                return self.wait(min(seconds, available / (len(stages) - index)))
            except (subprocess.TimeoutExpired, TimeoutError):
                continue
        raise RuntimeError(f'owned child {self.proc.pid} did not reap within cleanup deadline')

    def record(self):
        return {'pid': self.proc.pid, 'start_ticks': self.start_ticks,
                'actual_wait': self.actual_wait, 'pidfd_retained': self.pidfd is not None,
                'signals': list(self.signals), 'errors': list(self.errors)}


class Processes:
    def __init__(self, matrix_seconds=1800, cleanup_seconds=90, command_seconds=30):
        if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
            raise RuntimeError('Linux pidfd support is required for owned cleanup')
        self.deadline = Deadline(matrix_seconds)
        self.cleanup_seconds = cleanup_seconds
        self.command_seconds = command_seconds
        # Validate bounds before spawning, without starting the cleanup clock.
        Deadline(cleanup_seconds)
        Deadline(command_seconds)
        self.cleanup_deadline = None
        self.diagnostic_deadline = None
        self.scopes = []
        self.children = []

    def budget(self):
        base = self.diagnostic_deadline or self.deadline
        return min([base, *self.scopes], key=lambda deadline: deadline.end)

    @contextmanager
    def within(self, seconds):
        deadline = Deadline(self.budget().remaining(seconds))
        self.scopes.append(deadline)
        try:
            yield
        finally:
            self.scopes.pop()

    def sleep(self, seconds):
        self.budget().sleep(seconds)

    def begin_diagnostics(self):
        # One total diagnostic slice, leaving at least three quarters of the
        # remaining cleanup time for owned termination and actual waits.
        self.diagnostic_deadline = Deadline(min(10, self.cleanup_budget().remaining() / 4))

    def end_diagnostics(self):
        self.diagnostic_deadline = None

    def cleanup_budget(self):
        return self.cleanup_deadline or self.deadline

    def begin_cleanup(self):
        if self.cleanup_deadline is None:
            self.cleanup_deadline = Deadline(self.cleanup_seconds)
        return self.cleanup_deadline

    def spawn(self, args, **kwargs):
        self.budget().remaining()
        proc = subprocess.Popen(args, **kwargs)
        child = Child(proc)
        self.children.append(child)  # Retain ownership before optional observations.
        child.bind()
        return child

    def receive(self, lines, seconds):
        try:
            return lines.get(timeout=self.budget().remaining(seconds))
        except queue.Empty as error:
            raise TimeoutError('worker response deadline expired') from error

    def send(self, child, text, *, seconds=5, cleanup=False):
        outer = self.cleanup_budget() if cleanup else self.budget()
        deadline = Deadline(outer.remaining(seconds))
        data = text.encode('utf-8')
        fd = child.proc.stdin.fileno()
        os.set_blocking(fd, False)
        while data:
            _, writable, _ = select.select([], [fd], [], deadline.remaining())
            if not writable:
                raise TimeoutError('worker stdin deadline expired')
            try:
                count = os.write(fd, data)
            except BlockingIOError:
                continue
            if count <= 0:
                raise BrokenPipeError('worker stdin closed')
            data = data[count:]

    def run(self, args, *, input=None):
        child = self.spawn(args, stdin=subprocess.PIPE if input is not None else None,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            stdout, stderr = child.proc.communicate(input, timeout=self.budget().remaining(self.command_seconds))
            child.wait(0)
            if child.actual_wait:
                raise RuntimeError(f'{args}: {stderr}')
            return stdout
        except BaseException:
            if child.actual_wait is None:
                try:
                    # A recoverable command failure must not start the final
                    # matrix cleanup clock. Keep this child's cleanup local.
                    local = self.diagnostic_deadline or Deadline(min(15, self.cleanup_seconds))
                    child.finish(local)
                except Exception as error:
                    child.errors.append(str(error))
            raise
        finally:
            # communicate can time out on inherited pipes even after its direct
            # child exits. Do not start a second unbounded drain.
            if child.actual_wait is not None:
                for pipe in (child.proc.stdin, child.proc.stdout, child.proc.stderr):
                    if pipe is not None:
                        pipe.close()

    def close_all(self):
        failures = []
        deadline = self.begin_cleanup()
        for child in reversed(self.children):
            try:
                child.finish(deadline)
            except Exception as error:
                child.errors.append(str(error))
                failures.append(child.record())
        return failures
