#!/usr/bin/env python3
"""Regenerate the official macOS AppIcon.icns from assets/icon-macos.svg.

Usage (on macOS with Homebrew librsvg installed):
    python3 packages/desktop/scripts/make_macos_icon.py

Requirements:
    - macOS `iconutil` (built into macOS at /usr/bin/iconutil)
    - `rsvg-convert` (`brew install librsvg`)
"""

from __future__ import annotations

import argparse
import os
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

ICONSET_ENTRIES: list[tuple[str, int]] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

EXPECTED_ICNS_CHUNKS = {
    "ic04", "ic05", "ic07", "ic08", "ic09", "ic10",
    "ic11", "ic12", "ic13", "ic14",
}


def find_tool(name: str, extra_dirs: tuple[str, ...] = ("/opt/homebrew/bin", "/usr/local/bin", "/usr/bin")) -> str | None:
    found = shutil.which(name)
    if found:
        return found
    for directory in extra_dirs:
        candidate = Path(directory) / name
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    return None


def parse_icns_chunks(icns_path: Path) -> list[tuple[str, int]]:
    data = icns_path.read_bytes()
    if len(data) < 8:
        raise RuntimeError(f"{icns_path} is too small ({len(data)} bytes)")
    magic, total_len = struct.unpack(">4sI", data[:8])
    if magic != b"icns":
        raise RuntimeError(f"{icns_path} has invalid magic {magic!r} (expected b'icns')")
    if total_len != len(data):
        raise RuntimeError(f"{icns_path} header length {total_len} != file size {len(data)}")

    chunks: list[tuple[str, int]] = []
    pos = 8
    while pos < len(data):
        if pos + 8 > len(data):
            raise RuntimeError(f"{icns_path} truncated chunk header at offset {pos}")
        chunk_type, chunk_len = struct.unpack(">4sI", data[pos : pos + 8])
        if chunk_len < 8 or pos + chunk_len > len(data):
            raise RuntimeError(f"{icns_path} invalid chunk length {chunk_len} at offset {pos}")
        chunks.append((chunk_type.decode("latin1"), chunk_len))
        pos += chunk_len
    return chunks


def build_icns(svg_path: Path, out_path: Path, keep_iconset: Path | None = None, verify: bool = True) -> list[tuple[str, int]]:
    if not svg_path.is_file():
        raise FileNotFoundError(f"Source SVG not found: {svg_path}")

    rsvg_convert = find_tool("rsvg-convert")
    if not rsvg_convert:
        raise RuntimeError(
            "rsvg-convert not found. Install librsvg on macOS with: brew install librsvg"
        )

    iconutil = find_tool("iconutil")
    if not iconutil:
        raise RuntimeError(
            "iconutil not found. This script must be run on macOS where /usr/bin/iconutil is available."
        )

    out_path.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="prime-agent-icon-") as tmp_dir:
        tmp = Path(tmp_dir)
        iconset_dir = tmp / "AppIcon.iconset"
        iconset_dir.mkdir(parents=True, exist_ok=True)

        for filename, size in ICONSET_ENTRIES:
            target = iconset_dir / filename
            subprocess.run(
                [rsvg_convert, "-w", str(size), "-h", str(size), str(svg_path), "-o", str(target)],
                check=True,
            )

        tmp_icns = tmp / "AppIcon.icns"
        subprocess.run(
            [iconutil, "-c", "icns", str(iconset_dir), "-o", str(tmp_icns)],
            check=True,
        )

        chunks = parse_icns_chunks(tmp_icns)
        chunk_types = {ctype for ctype, _ in chunks}
        missing = sorted(EXPECTED_ICNS_CHUNKS - chunk_types)
        if missing:
            raise RuntimeError(f"Generated .icns is missing expected chunks: {missing}")

        if verify:
            roundtrip_dir = tmp / "roundtrip.iconset"
            subprocess.run(
                [iconutil, "-c", "iconset", str(tmp_icns), "-o", str(roundtrip_dir)],
                check=True,
            )
            unpacked = {p.name for p in roundtrip_dir.iterdir() if p.is_file()}
            expected_files = {name for name, _ in ICONSET_ENTRIES}
            missing_files = sorted(expected_files - unpacked)
            if missing_files:
                raise RuntimeError(f"Round-trip iconutil verification missed files: {missing_files}")

        if keep_iconset is not None:
            if keep_iconset.exists():
                shutil.rmtree(keep_iconset)
            shutil.copytree(iconset_dir, keep_iconset)

        shutil.copy2(tmp_icns, out_path)
        return chunks


def main(argv: list[str] | None = None) -> int:
    desktop_root = Path(__file__).resolve().parent.parent
    default_svg = desktop_root / "assets" / "icon-macos.svg"
    default_out = desktop_root / "assets" / "AppIcon.icns"

    parser = argparse.ArgumentParser(
        description="Build macOS AppIcon.icns directly from assets/icon-macos.svg."
    )
    parser.add_argument("--svg", type=Path, default=default_svg, help="Input SVG icon path")
    parser.add_argument("--out", type=Path, default=default_out, help="Output .icns path")
    parser.add_argument(
        "--keep-iconset",
        type=Path,
        default=None,
        help="Optional directory path to save the intermediate .iconset PNGs",
    )
    parser.add_argument(
        "--no-verify",
        action="store_true",
        help="Skip iconutil round-trip verification",
    )
    args = parser.parse_args(argv)

    chunks = build_icns(
        svg_path=args.svg.resolve(),
        out_path=args.out.resolve(),
        keep_iconset=args.keep_iconset.resolve() if args.keep_iconset else None,
        verify=not args.no_verify,
    )
    size_bytes = args.out.stat().st_size
    chunk_summary = ", ".join(f"{ctype}({clen}B)" for ctype, clen in chunks)
    print(f"Built {args.out} ({size_bytes:,} bytes)")
    print(f"Chunks ({len(chunks)}): {chunk_summary}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
