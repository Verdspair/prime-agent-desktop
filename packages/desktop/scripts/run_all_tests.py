#!/usr/bin/env python3
"""Build once and run all lib unit tests in isolated processes (safe against crashes/hangs)."""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_TOOLCHAIN = "nightly-2026-10-31"


def cargo_prefix() -> list[str]:
    """Build the cargo command prefix honoring PA_RUST_TOOLCHAIN (use 'none' or '' for system cargo)."""
    toolchain = os.environ.get("PA_RUST_TOOLCHAIN", DEFAULT_TOOLCHAIN).strip()
    if not toolchain or toolchain.lower() == "none":
        return ["cargo"]
    return ["rustup", "run", toolchain, "cargo"]


def find_test_exe(jobs: int = 2) -> str:
    cmd = [
        *cargo_prefix(),
        "test", f"-j{jobs}",
        "--lib", "--features", "test-support", "--no-run", "--message-format=json",
    ]
    r = subprocess.run(cmd, cwd=str(ROOT), capture_output=True, text=True, timeout=600)
    exe = None
    for line in r.stdout.splitlines():
        try:
            j = json.loads(line)
            if (
                j.get("reason") == "compiler-artifact"
                and j.get("target", {}).get("name") in ("pa_desktop",)
                and j.get("executable")
            ):
                exe = j["executable"]
        except Exception:
            pass
    if not exe or r.returncode != 0:
        print(r.stderr[-5000:], file=sys.stderr)
        for line in r.stdout.splitlines():
            try:
                j = json.loads(line)
                if j.get("reason") == "compiler-message" and j["message"].get("level") == "error":
                    print(j["message"].get("message"), file=sys.stderr)
                    for sp in j["message"].get("spans", []):
                        if sp.get("is_primary"):
                            print("  at", sp.get("file_name"), sp.get("line_start"), file=sys.stderr)
            except Exception:
                pass
        raise SystemExit(r.returncode or 1)
    return exe


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--jobs", type=int, default=2, help="Cargo build parallelism (-j)")
    ap.add_argument("--filter", default="")
    ap.add_argument("--timeout", type=int, default=30)
    args = ap.parse_args()

    exe = find_test_exe(jobs=args.jobs)
    r_list = subprocess.run([exe, "--list", "--format", "terse"], capture_output=True, text=True, timeout=30)
    tests = [
        line.split(": test")[0].strip()
        for line in r_list.stdout.splitlines()
        if line.endswith(": test") and (not args.filter or args.filter in line)
    ]
    print(f"Running {len(tests)} isolated tests (workers={args.workers})...")

    def run_one(tn: str):
        to = max(args.timeout, 70) if "sidebar_scale_and_menu_runtime" in tn else args.timeout
        t0 = time.time()
        try:
            r = subprocess.run([exe, tn, "--exact"], capture_output=True, text=True, timeout=to)
            if r.returncode != 0:
                return tn, False, (r.stdout + r.stderr)[-1200:]
            return tn, True, time.time() - t0
        except subprocess.TimeoutExpired:
            return tn, False, f"TIMEOUT after {to}s"

    t0 = time.time()
    failures = []
    passed = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        for tn, ok, info in pool.map(run_one, tests):
            if ok:
                passed += 1
            else:
                failures.append((tn, info))
                print(f"[FAIL] {tn}\n{info[:800]}")

    dt = time.time() - t0
    print(f"\nSummary: {passed}/{len(tests)} passed in {dt:.1f}s")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
