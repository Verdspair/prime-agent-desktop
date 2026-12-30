from __future__ import annotations

import os
import sys
import time
import unittest

sys.path.insert(0, os.path.dirname(__file__))
from test_repl import ReplProcess, one, stream_text


class ReplStreamingAndWindowsInterruptTest(unittest.TestCase):
    def setUp(self) -> None:
        self.repl = ReplProcess()

    def tearDown(self) -> None:
        self.repl.close()

    def test_interrupt_tight_sync_loop_fast_and_kernel_stays_healthy(self) -> None:
        self.repl.send(
            {
                "type": "execute",
                "id": "tight-loop",
                "code": "print('started', flush=True)\nx = 0\nwhile True:\n    x += 1",
            }
        )
        # Wait for cell to actually start executing before interrupting.
        while True:
            ev = self.repl.read_event(timeout=5)
            if ev.get("event") == "stdout" and "started" in ev.get("text", ""):
                break
        t0 = time.monotonic()
        self.repl.send({"type": "interrupt", "id": "tight-loop"})
        events = self.repl.until_done("tight-loop")
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 1.0, f"Tight sync loop interrupt took {elapsed:.3f}s")
        error = one(events, "error")
        self.assertIsNotNone(error)
        self.assertEqual(error["ename"], "KeyboardInterrupt")
        self.assertEqual(one(events, "done")["status"], "error")

        # Kernel remains healthy and retains state computed before the interrupt.
        follow = self.repl.execute("after-tight", "x > 0 and (1 + 1 == 2)")
        self.assertEqual(one(follow, "result")["text"], "True")
        self.assertEqual(one(follow, "done")["status"], "ok")

    # test-policy: allow conditional-or-disabled-test -- exercises Windows-specific PyThreadState_SetAsyncExc fallback when SIGINT is ignored
    @unittest.skipUnless(os.name == "nt", "Windows-specific PyThreadState_SetAsyncExc fallback test")
    def test_windows_interrupt_tight_loop_even_when_cell_ignores_sigint(self) -> None:
        code = (
            "import signal\n"
            "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
            "print('armed', flush=True)\n"
            "y = 0\n"
            "while True:\n"
            "    y += 1\n"
        )
        self.repl.send({"type": "execute", "id": "sigign-loop", "code": code})
        while True:
            ev = self.repl.read_event(timeout=5)
            if ev.get("event") == "stdout" and "armed" in ev.get("text", ""):
                break
        t0 = time.monotonic()
        self.repl.send({"type": "interrupt", "id": "sigign-loop"})
        events = self.repl.until_done("sigign-loop")
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 1.0, f"SIG_IGN sync loop interrupt took {elapsed:.3f}s")
        error = one(events, "error")
        self.assertIsNotNone(error)
        self.assertEqual(error["ename"], "KeyboardInterrupt")
        self.assertEqual(one(events, "done")["status"], "error")

        follow = self.repl.execute("after-sigign", "y > 0")
        self.assertEqual(one(follow, "result")["text"], "True")
        self.assertEqual(one(follow, "done")["status"], "ok")

    def test_stdout_flood_coalesces_preserves_head_and_tail_and_never_locks_shut(self) -> None:
        repl = ReplProcess(
            env={
                "PRIME_AGENT_REPL_LOSSLESS_STREAM_CHARS": "16384",
                "PRIME_AGENT_REPL_STREAM_BURST_MAX_CHARS": "4096",
                "PRIME_AGENT_REPL_STREAM_BURST_WINDOW_MS": "40",
            }
        )
        try:
            code = (
                "print('HEAD_MARKER_START')\n"
                "for i in range(25000):\n"
                "    print('row', i, 'A' * 60)\n"
                "print('TAIL_MARKER_END')\n"
            )
            t0 = time.monotonic()
            events = repl.execute("flood", code)
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 5.0, f"Flood cell took {elapsed:.3f}s")
            self.assertEqual(one(events, "done")["status"], "ok")
            stdout_events = [e for e in events if e.get("event") == "stdout"]
            # 25,000 print() calls = ~150,000 raw write() calls; coalescing + burst window keeps frames small.
            self.assertLess(len(stdout_events), 200)
            self.assertTrue(all(len(e["text"]) <= 65536 for e in stdout_events))
            joined = "".join(e["text"] for e in stdout_events)
            self.assertIn("HEAD_MARKER_START", joined)
            self.assertIn("TAIL_MARKER_END", joined)
            self.assertIn("omitted during burst", joined)

            # Next cell starts with a fresh lossless head budget.
            follow = repl.execute("after-flood", "print('CLEAN_NEXT_CELL')")
            self.assertEqual(stream_text(follow, "stdout"), "CLEAN_NEXT_CELL\n")
        finally:
            repl.close()

    def test_steady_output_past_lossless_budget_stays_lossless(self) -> None:
        repl = ReplProcess(
            env={
                "PRIME_AGENT_REPL_LOSSLESS_STREAM_CHARS": "2048",
                "PRIME_AGENT_REPL_STREAM_BURST_MAX_CHARS": "4096",
                "PRIME_AGENT_REPL_STREAM_BURST_WINDOW_MS": "20",
            }
        )
        try:
            code = (
                "import time\n"
                "print('H' * 2500)\n"
                "for k in range(5):\n"
                "    time.sleep(0.03)\n"
                "    print(f'STEP_{k}')\n"
            )
            events = repl.execute("steady", code)
            self.assertEqual(one(events, "done")["status"], "ok")
            joined = stream_text(events, "stdout")
            for k in range(5):
                self.assertIn(f"STEP_{k}", joined)
            self.assertNotIn("omitted during burst", joined)
        finally:
            repl.close()

    def test_execute_max_output_chars_raises_lossless_budget(self) -> None:
        repl = ReplProcess(
            env={
                "PRIME_AGENT_REPL_LOSSLESS_STREAM_CHARS": "2048",
                "PRIME_AGENT_REPL_STREAM_BURST_MAX_CHARS": "512",
            }
        )
        try:
            repl.send(
                {
                    "type": "execute",
                    "id": "big-lossless",
                    "code": "import sys\nsys.stdout.write('Z' * 12000)",
                    "max_output_chars": 16384,
                }
            )
            events = repl.until_done("big-lossless")
            self.assertEqual(one(events, "done")["status"], "ok")
            self.assertEqual(stream_text(events, "stdout"), "Z" * 12000)
        finally:
            repl.close()

    def test_raw_fd_flood_drains_cleanly_with_bounded_frames(self) -> None:
        repl = ReplProcess(
            env={
                "PRIME_AGENT_REPL_LOSSLESS_STREAM_CHARS": "8192",
                "PRIME_AGENT_REPL_STREAM_BURST_MAX_CHARS": "4096",
                "PRIME_AGENT_REPL_STREAM_BURST_WINDOW_MS": "40",
            }
        )
        try:
            code = (
                "import os\n"
                "os.write(1, b'FD_HEAD\\n')\n"
                "chunk = b'B' * 8192\n"
                "for _ in range(64):\n"
                "    os.write(1, chunk)\n"
                "os.write(1, b'\\nFD_TAIL\\n')\n"
            )
            events = repl.execute("fd-flood", code)
            self.assertEqual(one(events, "done")["status"], "ok")
            raw_events = [e for e in events if e.get("event") == "stdout" and e.get("id") is None]
            self.assertTrue(all(len(e["text"]) <= 65536 for e in raw_events))
            joined = "".join(e["text"] for e in raw_events)
            self.assertIn("FD_HEAD", joined)
            self.assertIn("FD_TAIL", joined)
        finally:
            repl.close()

    def test_interrupt_active_stdout_flood_recovers_fast(self) -> None:
        repl = ReplProcess(
            env={
                "PRIME_AGENT_REPL_LOSSLESS_STREAM_CHARS": "8192",
                "PRIME_AGENT_REPL_STREAM_BURST_MAX_CHARS": "4096",
                "PRIME_AGENT_REPL_STREAM_BURST_WINDOW_MS": "40",
            }
        )
        try:
            repl.send(
                {
                    "type": "execute",
                    "id": "flood-abort",
                    "code": "i = 0\nwhile True:\n    i += 1\n    print('flood', i, 'X' * 80)",
                }
            )
            # Wait until at least one stdout frame arrives.
            while True:
                ev = repl.read_event(timeout=5)
                if ev.get("event") == "stdout":
                    break
            t0 = time.monotonic()
            repl.send({"type": "interrupt", "id": "flood-abort"})
            events = repl.until_done("flood-abort")
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 1.0, f"Interrupting stdout flood took {elapsed:.3f}s")
            self.assertEqual(one(events, "error")["ename"], "KeyboardInterrupt")
            self.assertEqual(one(events, "done")["status"], "error")
            follow = repl.execute("after-flood-abort", "40 + 2")
            self.assertEqual(one(follow, "result")["text"], "42")
        finally:
            repl.close()


if __name__ == "__main__":
    unittest.main()
