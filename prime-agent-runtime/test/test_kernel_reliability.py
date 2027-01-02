"""Deterministic reliability unit tests for Batch 2G Python runtime fixes (#2, #3, #7, #9, #10, #12, #14)."""

from __future__ import annotations

import asyncio
import ctypes
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from types import SimpleNamespace
from unittest import mock

import importlib

from rlm import _winjob, mcp, repl

bash_module = importlib.import_module("rlm.bash")


class _ReplHarness:
    """Minimal isolated child-process harness for rlm.repl."""

    def __init__(self, cwd: str) -> None:
        env = dict(os.environ)
        for key in (
            "PRIME_AGENT_INTERNAL_ORPHAN_PROCESS_JOURNAL",
            "PRIME_AGENT_BASH_SHELL",
            "PRIME_AGENT_BASH_COMMAND_PREFIX",
            "PRIME_AGENT_KERNEL_OWNER_PID",
        ):
            env.pop(key, None)
        src_dir = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "src"))
        existing = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = src_dir if not existing else f"{src_dir}{os.pathsep}{existing}"
        self.proc = subprocess.Popen(
            [sys.executable, "-m", "rlm.repl"],
            cwd=cwd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        ready = self.read_event(timeout=10)
        assert ready.get("event") == "ready", f"unexpected ready frame: {ready!r}"

    def send(self, req: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(req) + "\n").encode("utf-8"))
        self.proc.stdin.flush()

    def read_event(self, timeout: float = 10.0) -> dict:
        assert self.proc.stdout is not None
        result: list[bytes] = []

        def reader() -> None:
            result.append(self.proc.stdout.readline())

        t = threading.Thread(target=reader, daemon=True)
        t.start()
        t.join(timeout=timeout)
        if t.is_alive():
            raise TimeoutError(f"timed out after {timeout}s reading protocol frame")
        raw = result[0]
        if not raw:
            raise EOFError("protocol stdout EOF")
        # Every line must be valid complete JSON (verifies no torn protocol frames).
        return json.loads(raw.decode("utf-8"))

    def until_done(self, rid: str, timeout: float = 10.0) -> list[dict]:
        events: list[dict] = []
        deadline = time.monotonic() + timeout
        while True:
            remaining = max(0.05, deadline - time.monotonic())
            ev = self.read_event(timeout=remaining)
            events.append(ev)
            if ev.get("event") == "done" and ev.get("id") == rid:
                return events

    def close(self) -> None:
        if self.proc.poll() is None:
            try:
                self.proc.kill()
            except OSError:
                pass
            try:
                self.proc.wait(timeout=5)
            except Exception:
                pass
        for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


class Bug02SendSigintAtomicityTest(unittest.TestCase):
    """#2: KeyboardInterrupt mid-_send() must never write a torn JSON frame."""

    def test_send_defers_sigint_handler_until_full_frame_written(self) -> None:
        r_fd, w_fd = os.pipe()
        self.addCleanup(lambda: os.close(r_fd))
        self.addCleanup(lambda: os.close(w_fd))

        prev_fd = repl._protocol_fd
        prev_sig = signal.signal(signal.SIGINT, repl._sigint_handler)
        prev_target = repl._sigint_target
        prev_finishing = repl._finishing_rid
        prev_depth = repl._protocol_send_depth
        prev_interrupted = repl._send_interrupted

        def restore() -> None:
            repl._protocol_fd = prev_fd
            signal.signal(signal.SIGINT, prev_sig)
            repl._sigint_target = prev_target
            repl._finishing_rid = prev_finishing
            repl._protocol_send_depth = prev_depth
            repl._send_interrupted = prev_interrupted

        self.addCleanup(restore)

        repl._protocol_fd = w_fd
        repl._finishing_rid = "cell-1"
        repl._sigint_target = "cell-1"

        real_write = os.write
        chunks_written = 0

        def chunked_write(fd: int, data: bytes | memoryview) -> int:
            nonlocal chunks_written
            if fd != w_fd:
                return real_write(fd, data)
            view = memoryview(data)
            part = view[:16]
            n = real_write(fd, part)
            chunks_written += 1
            if chunks_written == 1:
                # Raise SIGINT right after the first partial chunk.
                signal.raise_signal(signal.SIGINT)
            return n

        payload = {"event": "display", "id": "cell-1", "data": {"text/plain": "x" * 200}}
        with mock.patch.object(os, "write", side_effect=chunked_write):
            with self.assertRaises(KeyboardInterrupt):
                repl._send(payload)

        self.assertGreater(chunks_written, 1)
        # Lock must be released and the complete JSON line ending in '\n' must be in the pipe.
        self.assertTrue(repl._write_lock.acquire(blocking=False))
        repl._write_lock.release()
        raw = os.read(r_fd, 65536)
        self.assertTrue(raw.endswith(b"\n"))
        self.assertEqual(json.loads(raw.decode("utf-8")), payload)

    def test_send_parks_custom_default_sigint_handler_until_full_frame_written(self) -> None:
        r_fd, w_fd = os.pipe()
        self.addCleanup(lambda: os.close(r_fd))
        self.addCleanup(lambda: os.close(w_fd))

        prev_fd = repl._protocol_fd
        prev_sig = signal.signal(signal.SIGINT, signal.default_int_handler)

        def restore() -> None:
            repl._protocol_fd = prev_fd
            signal.signal(signal.SIGINT, prev_sig)

        self.addCleanup(restore)
        repl._protocol_fd = w_fd

        real_write = os.write
        calls = 0

        def chunked_write(fd: int, data: bytes | memoryview) -> int:
            nonlocal calls
            if fd != w_fd:
                return real_write(fd, data)
            n = real_write(fd, memoryview(data)[:12])
            calls += 1
            if calls == 1:
                signal.raise_signal(signal.SIGINT)
            return n

        payload = {"event": "stdout", "id": "c2", "text": "hello-atomic-world" * 10}
        with mock.patch.object(os, "write", side_effect=chunked_write):
            with self.assertRaises(KeyboardInterrupt):
                repl._send(payload)

        raw = os.read(r_fd, 65536)
        self.assertTrue(raw.endswith(b"\n"))
        self.assertEqual(json.loads(raw.decode("utf-8")), payload)


class Bug03ShutdownPreemptsActiveCellTest(unittest.TestCase):
    """#3: shutdown request and stdin EOF preempt busy cells and reap live bash handles."""

    def test_shutdown_preempts_sync_sleep_and_kills_live_bash_handle(self) -> None:
        with tempfile.TemporaryDirectory(prefix="b2g-repl-shutdown-") as tmp:
            server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            self.addCleanup(server.close)
            server.bind(("127.0.0.1", 0))
            port = server.getsockname()[1]
            server.listen()
            server.settimeout(10.0)

            harness = _ReplHarness(tmp)
            self.addCleanup(harness.close)

            # Start a background bash() handle that holds a loopback socket open, then enter sync sleep.
            bg_py = (
                f"import os, socket; s = socket.create_connection(('127.0.0.1', {port})); "
                "s.sendall(f'{os.getpid()}\n'.encode()); s.recv(1)"
            )
            shell_cmd = f"{sys.executable} -c {bg_py!r}"
            code = (
                "import time\n"
                "from rlm import bash\n"
                f"h = bash({shell_cmd!r})\n"
                "print('STARTED', flush=True)\n"
                "time.sleep(60)\n"
            )
            harness.send({"type": "execute", "id": "busy-cell", "code": code})
            while True:
                ev = harness.read_event(timeout=10)
                if ev.get("event") == "stdout" and "STARTED" in ev.get("text", ""):
                    break
            conn, _ = server.accept()
            self.addCleanup(conn.close)
            conn.settimeout(5.0)
            raw_pid = b""
            while not raw_pid.endswith(b"\n"):
                chunk = conn.recv(64)
                if not chunk:
                    break
                raw_pid += chunk
            bg_pid = int(raw_pid.decode("utf-8").strip())
            self.addCleanup(lambda: _safe_kill(bg_pid))

            t0 = time.monotonic()
            harness.send({"type": "shutdown", "id": "sd-1"})
            events = harness.until_done("sd-1", timeout=3.0)
            elapsed = time.monotonic() - t0

            self.assertLess(elapsed, 2.5)
            self.assertEqual(harness.proc.wait(timeout=5), 0)
            self.assertTrue(any(e.get("event") == "done" and e.get("id") == "sd-1" and e.get("status") == "ok" for e in events))

            # Background bash handle's process group must be killed by _kill_live_handles(),
            # closing the child's socket deterministically with EOF.
            conn.settimeout(3.0)
            self.assertEqual(conn.recv(1), b"")

    def test_shutdown_preempts_async_sleep(self) -> None:
        with tempfile.TemporaryDirectory(prefix="b2g-repl-async-sd-") as tmp:
            harness = _ReplHarness(tmp)
            self.addCleanup(harness.close)
            harness.send(
                {
                    "type": "execute",
                    "id": "async-busy",
                    "code": "import asyncio\nprint('READY', flush=True)\nawait asyncio.sleep(60)\n",
                }
            )
            while True:
                ev = harness.read_event(timeout=10)
                if ev.get("event") == "stdout" and "READY" in ev.get("text", ""):
                    break

            t0 = time.monotonic()
            harness.send({"type": "shutdown", "id": "sd-async"})
            harness.until_done("sd-async", timeout=3.0)
            self.assertLess(time.monotonic() - t0, 2.0)
            self.assertEqual(harness.proc.wait(timeout=5), 0)


def _safe_kill(pid: int) -> None:
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass


class Bug07BashHandleInitInterruptCleanupTest(unittest.TestCase):
    """#7: KeyboardInterrupt after spawn in BashHandle.__init__ must not leak process, FDs, or _live_handles."""

    def setUp(self) -> None:
        patcher = mock.patch.dict(os.environ, {}, clear=False)
        patcher.start()
        self.addCleanup(patcher.stop)
        os.environ.pop("PRIME_AGENT_INTERNAL_ORPHAN_PROCESS_JOURNAL", None)

    def _assert_cleaned(self, spawned: list[subprocess.Popen], before_live: set) -> None:
        self.assertEqual(len(spawned), 1)
        proc = spawned[0]
        # Child must be killed and reaped.
        self.assertIsNotNone(proc.poll())
        # Live handles set must not retain the aborted handle.
        with bash_module._live_lock:
            self.assertEqual(set(bash_module._live_handles), before_live)

    def test_keyboard_interrupt_during_record_journal_cleans_up(self) -> None:
        spawned: list[subprocess.Popen] = []
        real_popen = subprocess.Popen
        with bash_module._live_lock:
            before_live = set(bash_module._live_handles)

        def capture_popen(*args, **kwargs):
            p = real_popen(*args, **kwargs)
            spawned.append(p)
            return p

        with mock.patch.object(subprocess, "Popen", side_effect=capture_popen):
            with mock.patch.object(bash_module, "_record_journal", side_effect=KeyboardInterrupt):
                with self.assertRaises(KeyboardInterrupt):
                    bash_module.BashHandle("sleep 30")

        self._assert_cleaned(spawned, before_live)

    def test_keyboard_interrupt_during_partial_thread_start_cleans_up_without_double_close(self) -> None:
        spawned: list[subprocess.Popen] = []
        real_popen = subprocess.Popen
        real_start = threading.Thread.start
        starts = 0
        with bash_module._live_lock:
            before_live = set(bash_module._live_handles)

        def capture_popen(*args, **kwargs):
            p = real_popen(*args, **kwargs)
            spawned.append(p)
            return p

        def interrupt_on_third_thread(thread_self: threading.Thread) -> None:
            nonlocal starts
            starts += 1
            if starts == 3:
                raise KeyboardInterrupt("mid-thread-start")
            real_start(thread_self)

        with mock.patch.object(subprocess, "Popen", side_effect=capture_popen):
            with mock.patch.object(threading.Thread, "start", autospec=True, side_effect=interrupt_on_third_thread):
                with self.assertRaises(KeyboardInterrupt):
                    bash_module.BashHandle("sleep 30")

        self._assert_cleaned(spawned, before_live)

    def test_keyboard_interrupt_during_background_notice_kills_child(self) -> None:
        spawned: list[subprocess.Popen] = []
        started_threads: list[threading.Thread] = []
        real_popen = subprocess.Popen
        real_start = threading.Thread.start
        with bash_module._live_lock:
            before_live = set(bash_module._live_handles)

        def capture_popen(*args, **kwargs):
            p = real_popen(*args, **kwargs)
            spawned.append(p)
            return p

        def capture_start(thread_self: threading.Thread) -> None:
            started_threads.append(thread_self)
            real_start(thread_self)

        with mock.patch.object(subprocess, "Popen", side_effect=capture_popen):
            with mock.patch.object(threading.Thread, "start", autospec=True, side_effect=capture_start):
                with mock.patch.object(
                    bash_module.BashHandle,
                    "_schedule_background_completion_notice",
                    side_effect=KeyboardInterrupt,
                ):
                    with self.assertRaises(KeyboardInterrupt):
                        bash_module.BashHandle("sleep 30")

        self.assertEqual(len(spawned), 1)
        # _watch is running and kill(SIGKILL) was sent: child exits promptly and _live_handles drains.
        self.assertIsNotNone(spawned[0].wait(timeout=5))
        for thread in started_threads:
            thread.join(timeout=5.0)
            self.assertFalse(thread.is_alive())
        with bash_module._live_lock:
            self.assertEqual(set(bash_module._live_handles), before_live)


class Bug09PumpDrainInterruptTest(unittest.TestCase):
    """#9: _Pump.drain() interrupt must never leak drain sentinel bytes or drop cell results."""

    def test_interrupted_pump_drain_does_not_leak_sentinel_bytes(self) -> None:
        r_fd, w_fd = os.pipe()
        sent: list[dict] = []

        def cleanup() -> None:
            for fd in (w_fd,):
                try:
                    os.close(fd)
                except OSError:
                    pass

        self.addCleanup(cleanup)

        with mock.patch.object(repl, "_send", side_effect=sent.append):
            pump = repl._Pump(r_fd, w_fd, "stdout")
            self.addCleanup(lambda: os.close(pump._token_fd))
            self.addCleanup(lambda: os.close(r_fd))

            # Pause pump's _feed until after drain() is interrupted by KeyboardInterrupt.
            release_feed = threading.Event()
            real_feed = pump._feed

            def delayed_feed(chunk: bytes) -> None:
                release_feed.wait(timeout=5)
                real_feed(chunk)

            pump._feed = delayed_feed  # type: ignore[method-assign]

            real_wait = threading.Event.wait
            raised_once = False

            def interrupt_wait(ev_self: threading.Event, timeout: float | None = None) -> bool:
                nonlocal raised_once
                if not raised_once and ev_self is not release_feed:
                    raised_once = True
                    raise KeyboardInterrupt("interrupted while waiting for drain token")
                return real_wait(ev_self, timeout)

            os.write(w_fd, b"before-interrupt\n")
            with mock.patch.object(threading.Event, "wait", autospec=True, side_effect=interrupt_wait):
                with self.assertRaises(KeyboardInterrupt):
                    pump.drain()

            # Now let the pump thread process the buffered chunk (including the unread token)
            # and run a second normal drain to ensure full synchronization.
            os.write(w_fd, b"after-interrupt\n")
            release_feed.set()
            pump.drain()

        emitted = "".join(e.get("text", "") for e in sent if e.get("event") == "stdout")
        self.assertIn("before-interrupt\n", emitted)
        self.assertIn("after-interrupt\n", emitted)
        self.assertNotIn("<drain:", emitted)
        self.assertNotIn("\ufffd", emitted)

    def test_handle_execute_closes_interrupt_window_before_drain_preserving_result(self) -> None:
        sent: list[dict] = []
        prev_loop = repl._loop
        prev_sig = signal.signal(signal.SIGINT, repl._sigint_handler)

        def restore() -> None:
            repl._loop = prev_loop
            signal.signal(signal.SIGINT, prev_sig)

        self.addCleanup(restore)

        def drain_with_late_sigint() -> None:
            # A late SIGINT arriving during _drain_output must not abort drain or drop result_text.
            with repl._interrupt_lock:
                repl._sigint_target = "cell-drain"
            signal.raise_signal(signal.SIGINT)

        async def main() -> None:
            repl._loop = asyncio.get_running_loop()
            repl._inflight.add("cell-drain")
            await repl._handle_request(repl._handle_execute, {"id": "cell-drain", "code": "40 + 2"}, {})

        with mock.patch.object(repl, "_send", side_effect=sent.append):
            with mock.patch.object(repl, "_drain_output", side_effect=drain_with_late_sigint):
                asyncio.run(main())

        self.assertTrue(any(e.get("event") == "result" and e.get("text") == "42" for e in sent))
        self.assertTrue(any(e.get("event") == "done" and e.get("status") == "ok" for e in sent))


class Bug10NonStringKeysSnapshotTest(unittest.TestCase):
    """#10: Non-string keys in globals() or function __globals__ must not break snapshots/restore."""

    def test_snapshot_and_restore_ignore_non_string_keys_in_ns_and_function_globals(self) -> None:
        with tempfile.TemporaryDirectory(prefix="b2g-nonstring-") as tmp:
            snap_path = os.path.join(tmp, "state.dill")
            manifest_path = os.path.join(tmp, "state.json")

            fn_globals: dict = {1: "int-key", (2, 3): "tuple-key", "helper_val": 99, "__name__": "__main__"}
            exec("def fn():\n    return helper_val + 1\n", fn_globals)

            ns: dict = {
                1: "non-string-int",
                (4, 5): "non-string-tuple",
                "keep_me": 123,
                "fn": fn_globals["fn"],
            }
            snap = repl._snapshot_state(ns, snap_path, manifest_path, 1 << 20, 1 << 20, False)
            self.assertNotIn("error", snap)
            self.assertEqual(snap["saved"], ["fn", "keep_me"])

            revived_ns: dict = {}
            restored = repl._restore_state(revived_ns, snap_path)
            self.assertNotIn("error", restored)
            self.assertEqual(restored["restored"], ["fn", "keep_me"])
            self.assertEqual(revived_ns["keep_me"], 123)
            self.assertEqual(revived_ns["fn"](), 100)
            self.assertNotIn(1, revived_ns)
            self.assertNotIn((2, 3), revived_ns)


class Bug12WinJobCloseHthreadTest(unittest.TestCase):
    """#12: JobProcess.close() must close _hthread when not already closed by resume/cache."""

    def test_close_releases_both_hprocess_and_hthread_on_failed_resume_or_pre_resume_abort(self) -> None:
        fake_k32 = mock.Mock()
        fake_k32.ResumeThread.return_value = _winjob._RESUME_FAILED
        with mock.patch.object(_winjob, "_kernel32", return_value=fake_k32):
            proc = _winjob.JobProcess(201, 202, 4242, mock.Mock())
            self.assertFalse(proc.resume())
            fake_k32.CloseHandle.assert_not_called()

            proc.close()
            closed = sorted(c.args[0] for c in fake_k32.CloseHandle.call_args_list)
            self.assertEqual(closed, [201, 202])

            # Idempotent second close must not double-close either handle.
            proc.close()
            self.assertEqual(len(fake_k32.CloseHandle.call_args_list), 2)

    def test_deferred_close_after_wait_timeout_closes_both_handles(self) -> None:
        fake_k32 = mock.Mock()
        entered = threading.Event()
        release = threading.Event()

        def wfso(_handle, _millis):
            entered.set()
            release.wait(timeout=5)
            return _winjob._WAIT_TIMEOUT

        fake_k32.WaitForSingleObject.side_effect = wfso
        with mock.patch.object(_winjob, "_kernel32", return_value=fake_k32):
            proc = _winjob.JobProcess(301, 302, 9999, mock.Mock())
            wait_err: list[BaseException] = []

            def run_wait() -> None:
                try:
                    proc.wait(timeout=0.05)
                except BaseException as exc:
                    wait_err.append(exc)

            t = threading.Thread(target=run_wait, daemon=True)
            t.start()
            self.assertTrue(entered.wait(timeout=5))
            proc.close()
            # Deferred while wait() is in flight.
            fake_k32.CloseHandle.assert_not_called()
            release.set()
            t.join(timeout=5)
            self.assertEqual(len(wait_err), 1)
            self.assertIsInstance(wait_err[0], subprocess.TimeoutExpired)
            closed = sorted(c.args[0] for c in fake_k32.CloseHandle.call_args_list)
            self.assertEqual(closed, [301, 302])


class Bug14McpStderrTailCloseTest(unittest.TestCase):
    """#14: _StderrTail.close() must not block event loop when a grandchild inherits stderr, and _drain handles OSError."""

    def test_close_does_not_block_when_write_fd_inherited_by_grandchild(self) -> None:
        tail = mcp._StderrTail()
        # Duplicate write_fd to simulate a detached grandchild keeping the pipe write end open.
        inherited_fd = os.dup(tail.fileno())
        self.addCleanup(lambda: _safe_close(inherited_fd))

        drained = threading.Event()
        real_append = tail._append

        def notify_append(chunk: bytes) -> None:
            real_append(chunk)
            if b"hello diagnostic" in tail._buffer:
                drained.set()

        tail._append = notify_append  # type: ignore[method-assign]
        tail.write("hello diagnostic\n")
        self.assertTrue(drained.wait(timeout=2.0))

        t0 = time.monotonic()
        tail.close()
        elapsed = time.monotonic() - t0
        # Previously blocked synchronously for 1.0s via self._reader.join(timeout=1).
        self.assertLess(elapsed, 0.2)

        if os.name == "posix":
            # On POSIX, wakeup pipe terminates the drain thread promptly even while inherited_fd stays open.
            tail._reader.join(timeout=2.0)
            self.assertFalse(tail._reader.is_alive())

    def test_drain_handles_oserror_without_unhandled_thread_exception(self) -> None:
        uncaught: list[threading.ExceptHookArgs] = []
        prev_hook = threading.excepthook
        threading.excepthook = uncaught.append
        self.addCleanup(setattr, threading, "excepthook", prev_hook)

        real_read = os.read
        tail_holder: list[mcp._StderrTail] = []

        def failing_read(fd: int, n: int) -> bytes:
            if tail_holder and fd == tail_holder[0]._read_fd:
                raise OSError("simulated pipe read failure")
            return real_read(fd, n)

        with mock.patch.object(os, "read", side_effect=failing_read):
            tail = mcp._StderrTail()
            tail_holder.append(tail)
            tail.write("trigger-read\n")
            tail._reader.join(timeout=2.0)
            tail.close()

        self.assertFalse(tail._reader.is_alive())
        self.assertEqual(uncaught, [])


def _safe_close(fd: int) -> None:
    try:
        os.close(fd)
    except OSError:
        pass


if __name__ == "__main__":
    unittest.main()
