#!/usr/bin/env python3
"""Fast incremental hot-reload loop for Prime Agent Desktop (native GPUI).

GPUI builds element trees natively at compile time (no JS-style in-memory DOM hot swap).
This script provides the closest equivalent:
  1. Watches `src/**/*.rs`, `locales/*.json`, `assets/layouts/*.json` with a 400 ms debounce.
  2. Runs incremental `cargo build` (only the changed crate recompiles; dependencies cached).
  3. Kills ONLY the previously launched dev GUI PID (never python.exe or unrelated node.exe)
     and relaunches `target/debug/prime-agent-desktop.exe` with the isolated desktop env so
     it reconnects to `gui-host` and reloads the latest session transcript.

Usage:
  python scripts/dev_watch.py                 # debug build + auto relaunch on save
  python scripts/dev_watch.py --once          # build and launch once, do not watch
  python scripts/dev_watch.py --fast-link     # reduce debuginfo to line tables for faster linking
"""
from __future__ import annotations

import argparse
import os
import pathlib
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
WATCH_DIRS = [ROOT / "src", ROOT / "locales", ROOT / "assets" / "layouts"]
WATCH_EXTS = {".rs", ".json"}
BIN_PATH = ROOT / "target" / "debug" / "prime-agent-desktop.exe"


def snapshot() -> dict[str, int]:
    state: dict[str, int] = {}
    for d in WATCH_DIRS:
        if not d.exists():
            continue
        for p in d.rglob("*"):
            if p.is_file() and p.suffix in WATCH_EXTS:
                try:
                    state[str(p)] = p.stat().st_mtime_ns
                except OSError:
                    pass
    return state


def dev_env() -> dict[str, str]:
    env = dict(os.environ)
    share = pathlib.Path.home() / ".local" / "share" / "prime-agent-desktop"
    env["PA_DAEMON_SOCKET"] = r"\\.\pipe\prime-agent-desktop-daemon"
    env["PA_GUI_PIPE"] = r"\\.\pipe\prime-agent-gui-desktop"
    env["PA_DESKTOP_MODE"] = "1"
    env["PA_DESKTOP_AGENT_DIR"] = str(share / "agent-home")
    env["PRIME_AGENT_CODING_AGENT_DIR"] = str(share / "agent-home")
    env["PRIME_AGENT_SESSION_DIR"] = str(share / "agent-home" / "sessions")
    env["PRIME_AGENT_KERNEL_VENV"] = str(share / "kernel-venv")
    env["PRIME_AGENT_KERNEL_PYTHON"] = str(share / "kernel-venv" / "Scripts" / "python.exe")
    # Point dev exe at freshly built gui-host bundle or repo dist
    gh_dist = ROOT.parent / "gui-host" / "dist" / "gui-host.mjs"
    if gh_dist.exists():
        env["PA_GUI_HOST_SCRIPT"] = str(gh_dist)
    return env


def kill_exact(pid: int | None) -> None:
    if not pid:
        return
    try:
        subprocess.run(["taskkill", "/PID", str(pid), "/F"], capture_output=True, timeout=5)
    except Exception:
        pass


def build(fast_link: bool) -> bool:
    cmd = ["rustup", "run", "nightly-2026-10-31", "cargo", "build", "--bin", "prime-agent-desktop"]
    env = dict(os.environ)
    if fast_link:
        env["RUSTFLAGS"] = "-C debuginfo=line-tables-only"
    t0 = time.time()
    print(f"[dev-watch] building... (pid {os.getpid()})", flush=True)
    r = subprocess.run(cmd, cwd=str(ROOT), env=env)
    dt = time.time() - t0
    if r.returncode == 0:
        print(f"[dev-watch] build OK in {dt:.1f}s", flush=True)
        return True
    print(f"[dev-watch] build FAILED ({dt:.1f}s); keeping previous running window", flush=True)
    return False


def launch() -> subprocess.Popen:
    # cwd = packages/gui-host so relative sibling resolution finds fresh bridge if needed
    p = subprocess.Popen([str(BIN_PATH)], cwd=str(ROOT), env=dev_env())
    print(f"[dev-watch] launched prime-agent-desktop pid={p.pid}", flush=True)
    return p


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--once", action="store_true")
    ap.add_argument("--fast-link", action="store_true")
    args = ap.parse_args()

    if build(args.fast_link):
        cur = launch()
    else:
        return 1
    if args.once:
        return 0

    prev = snapshot()
    try:
        while True:
            time.sleep(0.4)
            cur_snap = snapshot()
            if cur_snap != prev:
                # debounce burst of editor writes
                last_change = time.time()
                while time.time() - last_change < 0.4:
                    time.sleep(0.2)
                    nxt = snapshot()
                    if nxt == cur_snap:
                        break
                    cur_snap = nxt
                prev = cur_snap
                if build(args.fast_link):
                    kill_exact(cur.pid)
                    time.sleep(0.2)
                    cur = launch()
    except KeyboardInterrupt:
        print("\n[dev-watch] stopping (leaving last dev window open)")
        return 0


if __name__ == "__main__":
    sys.exit(main())
