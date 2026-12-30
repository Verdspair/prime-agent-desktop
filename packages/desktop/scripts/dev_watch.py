#!/usr/bin/env python3
"""Fast incremental hot-reload loop for Prime Agent Desktop (native GPUI).

GPUI builds element trees natively at compile time (no JS-style in-memory DOM hot swap).
This script provides the closest equivalent:
  1. Watches `src/**/*.rs`, `locales/*.json`, `assets/layouts/*.json` with a 400 ms debounce.
  2. Runs incremental `cargo build` (only the changed crate recompiles; dependencies cached).
  3. Kills ONLY the previously launched dev GUI PID (never unrelated python or node processes)
     and relaunches `target/debug/prime-agent-desktop[.exe]` with the isolated desktop env so
     it reconnects to `gui-host` and reloads the latest session transcript.

Usage:
  python scripts/dev_watch.py                 # debug build + auto relaunch on save
  python scripts/dev_watch.py --once          # build and launch once, do not watch
  python scripts/dev_watch.py --fast-link     # reduce debuginfo to line tables for faster linking

Environment:
  PA_RUST_TOOLCHAIN   Rust toolchain override (default: nightly-2026-10-31; set to 'none' or '' for system cargo)
"""
from __future__ import annotations

import argparse
import os
import pathlib
import signal
import subprocess
import sys
import time

IS_WIN = sys.platform == "win32"
ROOT = pathlib.Path(__file__).resolve().parent.parent
WATCH_DIRS = [ROOT / "src", ROOT / "locales", ROOT / "assets" / "layouts"]
WATCH_EXTS = {".rs", ".json"}
BIN_NAME = "prime-agent-desktop.exe" if IS_WIN else "prime-agent-desktop"
BIN_PATH = ROOT / "target" / "debug" / BIN_NAME
DEFAULT_TOOLCHAIN = "nightly-2026-10-31"


def cargo_prefix() -> list[str]:
    """Build the cargo command prefix honoring PA_RUST_TOOLCHAIN (use 'none' or '' for system cargo)."""
    toolchain = os.environ.get("PA_RUST_TOOLCHAIN", DEFAULT_TOOLCHAIN).strip()
    if not toolchain or toolchain.lower() == "none":
        return ["cargo"]
    return ["rustup", "run", toolchain, "cargo"]


def resolve_desktop_home(env: dict[str, str]) -> pathlib.Path:
    override = env.get("PA_DESKTOP_HOME", "").strip()
    if override:
        return pathlib.Path(override).expanduser()
    if sys.platform == "win32":
        return pathlib.Path.home() / ".local" / "share" / "prime-agent-desktop"
    if sys.platform == "darwin":
        app_support = pathlib.Path.home() / "Library" / "Application Support" / "prime-agent-desktop"
        legacy_local = pathlib.Path.home() / ".local" / "share" / "prime-agent-desktop"
        if legacy_local.exists() and not app_support.exists():
            return legacy_local
        return app_support
    xdg_data = env.get("XDG_DATA_HOME", "").strip()
    if xdg_data and os.path.isabs(xdg_data):
        return pathlib.Path(xdg_data) / "prime-agent-desktop"
    return pathlib.Path.home() / ".local" / "share" / "prime-agent-desktop"


def resolve_runtime_dir(env: dict[str, str]) -> pathlib.Path:
    override = env.get("PA_DESKTOP_RUNTIME_DIR", "").strip()
    if override:
        return pathlib.Path(override).expanduser()
    if sys.platform.startswith("linux"):
        xdg_rt = env.get("XDG_RUNTIME_DIR", "").strip()
        if xdg_rt and os.path.isabs(xdg_rt):
            return pathlib.Path(xdg_rt) / "prime-agent-desktop"
    uid = os.getuid() if hasattr(os, "getuid") else 0
    return pathlib.Path(f"/tmp/prime-agent-desktop-{uid}")


def resolve_kernel_python(venv: pathlib.Path) -> pathlib.Path:
    if sys.platform == "win32":
        return venv / "Scripts" / "python.exe"
    py3 = venv / "bin" / "python3"
    py = venv / "bin" / "python"
    if py3.exists():
        return py3
    if py.exists():
        return py
    return py3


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
    desktop_home = resolve_desktop_home(env)
    agent_home = desktop_home / "agent-home"
    sessions_dir = agent_home / "sessions"
    kernel_venv = desktop_home / "kernel-venv"

    env["PA_DESKTOP_MODE"] = "1"
    env["PA_DESKTOP_HOME"] = str(desktop_home)
    env["PA_DESKTOP_AGENT_DIR"] = str(agent_home)
    env["PA_DESKTOP_SESSION_DIR"] = str(sessions_dir)
    env["PA_DESKTOP_PREFS_PATH"] = str(desktop_home / "gui-desktop-prefs.json")
    env["PRIME_AGENT_CODING_AGENT_DIR"] = str(agent_home)
    env["PRIME_AGENT_SESSION_DIR"] = str(sessions_dir)
    env["PRIME_AGENT_KERNEL_VENV"] = str(kernel_venv)
    env["PYTHONUTF8"] = "1"

    if sys.platform == "win32":
        env["PA_DAEMON_SOCKET"] = r"\\.\pipe\prime-agent-desktop-daemon"
        env["PA_GUI_PIPE"] = r"\\.\pipe\prime-agent-gui-desktop"
    else:
        runtime_dir = resolve_runtime_dir(env)
        env["PA_DESKTOP_RUNTIME_DIR"] = str(runtime_dir)
        env["PA_DAEMON_SOCKET"] = str(runtime_dir / "daemon.sock")
        env["PA_GUI_PIPE"] = str(runtime_dir / "gui.sock")
        env["PA_GUI_PIPE_FILE"] = str(runtime_dir / "gui.pipe")

    if not env.get("PRIME_AGENT_KERNEL_PYTHON"):
        kernel_py = resolve_kernel_python(kernel_venv)
        if kernel_py.exists():
            env["PRIME_AGENT_KERNEL_PYTHON"] = str(kernel_py)

    # Point dev exe at freshly built gui-host bundle or repo dist
    gh_dist = ROOT.parent / "gui-host" / "dist" / "gui-host.mjs"
    if gh_dist.exists():
        env["PA_GUI_HOST_SCRIPT"] = str(gh_dist)
    return env


def kill_exact(pid: int | None, proc: subprocess.Popen | None = None) -> None:
    if not pid:
        return
    if sys.platform == "win32":
        try:
            subprocess.run(["taskkill", "/PID", str(pid), "/F"], capture_output=True, timeout=5)
        except Exception:
            pass
        return

    # POSIX: graceful SIGTERM -> short wait -> SIGKILL fallback
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    except OSError:
        return

    if proc is not None:
        try:
            proc.wait(timeout=2.0)
            return
        except subprocess.TimeoutExpired:
            pass
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            return
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass
        return

    deadline = time.monotonic() + 2.0
    while time.monotonic() < deadline:
        try:
            waited_pid, _ = os.waitpid(pid, os.WNOHANG)
            if waited_pid == pid:
                return
        except ChildProcessError:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            except OSError:
                return
        time.sleep(0.1)

    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass
    try:
        os.waitpid(pid, os.WNOHANG)
    except OSError:
        pass


def build(fast_link: bool) -> bool:
    cmd = [*cargo_prefix(), "build", "--bin", "prime-agent-desktop"]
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
    # cwd = packages/desktop so relative assets/locales resolve cleanly during dev
    p = subprocess.Popen([str(BIN_PATH)], cwd=str(ROOT), env=dev_env())
    print(f"[dev-watch] launched {BIN_NAME} pid={p.pid}", flush=True)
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
                    kill_exact(cur.pid, cur)
                    time.sleep(0.2)
                    cur = launch()
    except KeyboardInterrupt:
        print("\n[dev-watch] stopping (leaving last dev window open)")
        return 0


if __name__ == "__main__":
    sys.exit(main())
