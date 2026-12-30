#!/usr/bin/env python3
"""Build the Windows NSIS installer for Prime Agent Desktop.

Usage:
    python packages/desktop/scripts/make-installer.py \
        --version 0.9.8-desktop-3 \
        --payload-dir C:/path/to/staging/or/extracted-portable \
        --out-dir packages/desktop/release \
        [--makensis "C:/Program Files (x86)/NSIS/makensis.exe"] \
        [--template packages/desktop/scripts/installer.nsi.in] \
        [--keep-nsi]

Payload layout expectation:
    --payload-dir may be the portable staging root (containing prime-agent-desktop.exe
    directly), an extracted portable zip root that contains a single top-level folder
    such as prime-agent-desktop-<ver>-win-x64/, or the portable zip file itself.
    The NSIS script flattens that single wrapper folder so $INSTDIR directly receives
    prime-agent-desktop.exe, runtime/, assets/, node_modules/, etc.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_TEMPLATE = SCRIPT_DIR / "installer.nsi.in"
DEFAULT_ICON = SCRIPT_DIR.parent / "assets" / "icon.ico"
DEFAULT_HELPER = SCRIPT_DIR / "installer-helper.ps1"
DEFAULT_WELCOME_BMP = SCRIPT_DIR / "installer-art" / "welcome-side.bmp"
DEFAULT_HEADER_BMP = SCRIPT_DIR / "installer-art" / "header-banner.bmp"
APP_NAME = "Prime Agent Desktop"
ASSET_ARCH = "win-x64"


def find_makensis(explicit: str | None) -> Path:
    candidates: list[Path] = []
    if explicit:
        p = Path(explicit).expanduser()
        if p.is_dir():
            candidates.append(p / "makensis.exe")
        else:
            candidates.append(p)
    env_nsis = os.environ.get("MAKENSIS") or os.environ.get("NSIS_MAKENSIS")
    if env_nsis:
        p = Path(env_nsis)
        candidates.append(p / "makensis.exe" if p.is_dir() else p)

    found = shutil.which("makensis") or shutil.which("makensis.exe")
    if found:
        candidates.append(Path(found))

    candidates.extend([
        Path(r"C:\Program Files (x86)\NSIS\makensis.exe"),
        Path(r"C:\Program Files\NSIS\makensis.exe"),
        Path(r"C:\Program Files (x86)\NSIS\Bin\makensis.exe"),
    ])
    # Also search a local portable NSIS checkout if the caller downloaded one.
    portable_root = Path.home() / "gui-research" / "nsis-portable"
    if portable_root.is_dir():
        candidates.extend(sorted(portable_root.glob("nsis-*/makensis.exe")))
        candidates.extend(sorted(portable_root.glob("nsis-*/Bin/makensis.exe")))

    for c in candidates:
        if c.is_file():
            return c.resolve()
    raise FileNotFoundError(
        "makensis.exe not found. Install NSIS 3.x, pass --makensis <path to makensis.exe>, "
        "or set MAKENSIS. GitHub windows-latest runners ship C:\\Program Files (x86)\\NSIS\\makensis.exe."
    )


def nsis_quote_path(p: Path | str) -> str:
    s = str(p) if str(p).startswith("\\\\?\\") else str(Path(p).resolve())
    if '"' in s or "$" in s:
        raise ValueError(f"Path contains characters unsupported by NSIS string literal: {s!r}")
    return s


def parse_nsis_version(version: str) -> str:
    """Return a numeric four-part Windows version (major.minor.patch.build) for VIProductVersion.

    Example: 0.9.8-desktop-3 -> 0.9.8.3 ; 0.9.9 -> 0.9.9.0
    """
    m = re.match(r"^v?(\d+)\.(\d+)\.(\d+)(?:-desktop-(\d+))?(?:[-+].*)?$", version.strip())
    if not m:
        raise ValueError(f"Unsupported version string for Windows VERSIONINFO: {version!r}")
    major, minor, patch, seq = int(m.group(1)), int(m.group(2)), int(m.group(3)), m.group(4)
    build = int(seq) if seq is not None else 0
    for n in (major, minor, patch, build):
        if n > 65535:
            raise ValueError(f"VERSIONINFO component > 65535 in {version!r}")
    return f"{major}.{minor}.{patch}.{build}"


def resolve_payload_root(payload: Path) -> Path:
    """Resolve a directory containing prime-agent-desktop.exe (or staging layout)."""
    payload = payload.resolve()
    if payload.is_file() and payload.suffix.lower() == ".zip":
        # Extraction is handled by the caller via extract_zip_payload.
        raise ValueError("Pass resolve_payload_dir() for zip files")
    if not payload.is_dir():
        raise FileNotFoundError(f"Payload directory does not exist: {payload}")
    if (payload / "prime-agent-desktop.exe").is_file():
        return payload
    # Single top-level directory produced by portable zip (stageName/...).
    subdirs = [p for p in payload.iterdir() if p.is_dir()]
    if len(subdirs) == 1 and (subdirs[0] / "prime-agent-desktop.exe").is_file():
        return subdirs[0]
    raise FileNotFoundError(
        f"Could not find prime-agent-desktop.exe directly inside {payload} or a single "
        "top-level wrapper directory. Check that the portable package was staged/built correctly."
    )


def fs_path(p: Path) -> str:
    """Return a Win32 extended-length path on Windows so >260 char payload paths never fail."""
    s = str(p.resolve())
    if os.name == "nt" and not s.startswith("\\\\?\\"):
        return "\\\\?\\" + s
    return s


def copy_tree_long(src: Path, dst: Path, ignore: tuple[str, ...] = ()) -> None:
    """shutil.copytree equivalent that tolerates paths longer than MAX_PATH (260 chars) on Windows."""
    import fnmatch
    os.makedirs(fs_path(dst), exist_ok=True)
    for entry in os.scandir(fs_path(src)):
        name = entry.name
        if any(fnmatch.fnmatch(name, pat) for pat in ignore):
            continue
        s = src / name
        d = dst / name
        if entry.is_dir(follow_symlinks=False):
            copy_tree_long(s, d, ignore)
        elif entry.is_file(follow_symlinks=False):
            shutil.copyfile(fs_path(s), fs_path(d))


def extract_zip_payload(zip_path: Path, work_dir: Path) -> Path:
    zip_path = zip_path.resolve()
    extract_to = work_dir / "z"
    os.makedirs(fs_path(extract_to), exist_ok=True)
    dest_root = extract_to.resolve()
    with zipfile.ZipFile(zip_path, "r") as zf:
        for member in zf.infolist():
            # Pure Posix path normalisation to avoid backslash tricks inside archives.
            rel = Path(*[part for part in member.filename.split("/") if part not in ("", ".")])
            target = extract_to / rel
            resolved = target.resolve()
            if dest_root != resolved and dest_root not in resolved.parents:
                raise ValueError(f"Unsafe path in zip member: {member.filename}")
            if member.is_dir() or member.filename.endswith("/"):
                os.makedirs(fs_path(target), exist_ok=True)
                continue
            os.makedirs(fs_path(target.parent), exist_ok=True)
            with zf.open(member, "r") as src_f, open(fs_path(target), "wb") as dst_f:
                shutil.copyfileobj(src_f, dst_f, length=1024 * 1024)
    return resolve_payload_root(extract_to)



def _write_bmp24(path: Path, width: int, height: int, pixel_fn) -> None:
    """Write a 24-bit uncompressed BMP without external dependencies."""
    row_bytes = width * 3
    padded = (row_bytes + 3) & ~3
    img_size = padded * height
    header_size = 54
    with path.open("wb") as f:
        f.write(b"BM")
        f.write(struct.pack("<IHHI", header_size + img_size, 0, 0, header_size))
        f.write(struct.pack("<IiiHHIIiiII", 40, width, height, 1, 24, 0, img_size, 2835, 2835, 0, 0))
        for y in range(height - 1, -1, -1):
            row = bytearray()
            for x in range(width):
                r, g, b = pixel_fn(x, y)
                row.extend((int(b) & 255, int(g) & 255, int(r) & 255))
            row.extend(b"\x00" * (padded - row_bytes))
            f.write(row)


def _generate_fallback_art(work: Path) -> tuple[Path, Path]:
    """Generate brand-purple gradient BMPs when installer-art BMPs are not checked in."""
    import math

    def lerp(a: float, b: float, t: float) -> float:
        return a + (b - a) * t

    def side_px(x: int, y: int):
        t = y / 313.0
        r = lerp(24, 76, t)
        g = lerp(23, 29, t)
        b = lerp(59, 149, t)
        # Soft purple glow near bottom center
        dx, dy = (x - 82) / 70.0, (y - 260) / 65.0
        glow = max(0.0, 1.0 - (dx * dx + dy * dy))
        r = min(255, r + 65 * glow)
        g = min(255, g + 20 * glow)
        b = min(255, b + 45 * glow)
        return r, g, b

    def header_px(x: int, y: int):
        t = x / 149.0
        if y >= 55:
            return (109, 40, 217)
        return (int(lerp(245, 255, t)), int(lerp(243, 255, t)), int(lerp(255, 255, t)))

    side_path = work / "welcome-side.bmp"
    header_path = work / "header-banner.bmp"
    _write_bmp24(side_path, 164, 314, side_px)
    _write_bmp24(header_path, 150, 57, header_px)
    return side_path, header_path


def validate_bmp24(path: Path, base_w: int, base_h: int) -> None:
    if not path.is_file():
        raise FileNotFoundError(f"Brand art BMP not found: {path}")
    with path.open("rb") as f:
        hdr = f.read(54)
    if len(hdr) < 54 or hdr[:2] != b"BM":
        raise ValueError(f"Not a BMP file: {path}")
    dib_size, w, h, _planes, bpp, comp = struct.unpack_from("<IiiHHI", hdr, 14)
    aw, ah = abs(w), abs(h)
    valid_sizes = {(base_w * s, base_h * s) for s in (1, 2, 3, 4)}
    if dib_size < 40 or (aw, ah) not in valid_sizes or bpp != 24 or comp != 0:
        raise ValueError(
            f"Invalid BMP format for {path}: size={w}x{h}, bpp={bpp}, compression={comp}; "
            f"expected {base_w}x{base_h} (or 2x/3x/4x HiDPI multiple) 24-bit uncompressed BMP"
        )


def render_nsi(
    template_text: str,
    *,
    version: str,
    payload_root: Path,
    icon_path: Path,
    out_exe: Path,
    helper_path: Path,
    welcome_bmp: Path,
    header_bmp: Path,
    compressor: str = "lzma",
) -> str:
    replacements = {
        "@APP_VERSION@": version,
        "@VERSION_QUAD@": parse_nsis_version(version),
        "@PAYLOAD_DIR_NSI@": nsis_quote_path(payload_root),
        "@APP_ICON_PATH@": nsis_quote_path(icon_path),
        "@OUT_FILE_NSI@": nsis_quote_path(out_exe),
        "@HELPER_PATH_NSI@": nsis_quote_path(helper_path),
        "@WELCOME_BITMAP_NSI@": nsis_quote_path(welcome_bmp),
        "@HEADER_BITMAP_NSI@": nsis_quote_path(header_bmp),
        "@COMPRESSOR@": compressor,
    }
    rendered = template_text
    for token, value in replacements.items():
        rendered = rendered.replace(token, value)
    leftover = re.findall(r"@[A-Z][A-Z0-9_]+@", rendered)
    if leftover:
        raise ValueError(f"Unreplaced template tokens in NSIS script: {sorted(set(leftover))}")
    return rendered


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def build_installer(args: argparse.Namespace) -> Path:
    version = args.version
    if not re.fullmatch(r"[A-Za-z0-9._-]+", version):
        raise ValueError(f"Unsafe version string for NSIS literals: {version!r}")

    icon = Path(args.icon).resolve() if args.icon else DEFAULT_ICON.resolve()
    if not icon.is_file():
        raise FileNotFoundError(f"Installer icon not found: {icon}")

    template_path = Path(args.template).resolve() if args.template else DEFAULT_TEMPLATE.resolve()
    template_text = template_path.read_text(encoding="utf-8")
    helper_path = Path(args.helper).resolve() if getattr(args, "helper", None) else DEFAULT_HELPER.resolve()
    if not helper_path.is_file():
        raise FileNotFoundError(f"Installer helper script not found: {helper_path}")

    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    out_exe = out_dir / f"prime-agent-desktop-{version}-{ASSET_ARCH}-setup.exe"

    makensis = find_makensis(args.makensis)

    # Stage payload so we never accidentally bundle an existing uninstall.exe from an install dir,
    # and always resolve top-level wrapper folders consistently (including extracted zips).
    short_tmp_root = Path(tempfile.gettempdir())
    with tempfile.TemporaryDirectory(prefix="pa-nsis-", dir=str(short_tmp_root)) as tmp:
        work = Path(tmp)
        payload_arg = Path(args.payload_dir).resolve()
        if payload_arg.is_file():
            if payload_arg.suffix.lower() != ".zip":
                raise ValueError(f"--payload-dir file input must be a .zip archive: {payload_arg}")
            payload_root = extract_zip_payload(payload_arg, work)
        else:
            payload_root = resolve_payload_root(payload_arg)

        # Copy to a clean staging folder to strip any stray uninstaller from a previous install
        # or user logs inside the payload folder.
        clean_payload = work / "p"
        copy_tree_long(
            payload_root,
            clean_payload,
            ignore=("uninstall.exe", "*.tmp"),
        )

        welcome_arg = Path(args.welcome_bmp).resolve() if getattr(args, "welcome_bmp", None) else DEFAULT_WELCOME_BMP.resolve()
        header_arg = Path(args.header_bmp).resolve() if getattr(args, "header_bmp", None) else DEFAULT_HEADER_BMP.resolve()
        if welcome_arg.is_file() and header_arg.is_file():
            welcome_bmp, header_bmp = welcome_arg, header_arg
        else:
            welcome_bmp, header_bmp = _generate_fallback_art(work)
        validate_bmp24(welcome_bmp, 164, 314)
        validate_bmp24(header_bmp, 150, 57)

        # Use extended-length prefix for compile-time source enumeration so >260 char
        # staging paths (deep node_modules) never fail inside makensis. NSIS stores only
        # relative payload paths inside the package, so installed paths stay clean.
        clean_payload_nsi = "\\\\?\\" + str(clean_payload.resolve())

        nsi_text = render_nsi(
            template_text,
            version=version,
            payload_root=clean_payload_nsi,
            icon_path=icon,
            out_exe=out_exe,
            helper_path=helper_path,
            welcome_bmp=welcome_bmp,
            header_bmp=header_bmp,
            compressor=getattr(args, "compressor", "lzma") or "lzma",
        )

        nsi_out_dir = Path(args.out_dir).resolve() if args.keep_nsi else work
        nsi_path = nsi_out_dir / f"prime-agent-desktop-{version}-installer.nsi"
        # UTF-8 with BOM so makensis reads non-ASCII literals reliably on all systems.
        nsi_path.write_text(nsi_text, encoding="utf-8-sig")

        print(f"[make-installer] version      : {version} ({parse_nsis_version(version)})")
        print(f"[make-installer] makensis     : {makensis}")
        print(f"[make-installer] payload      : {clean_payload}")
        print(f"[make-installer] icon         : {icon}")
        print(f"[make-installer] compressor   : {getattr(args, 'compressor', 'lzma') or 'lzma'} (non-solid)")
        print(f"[make-installer] brand art    : {welcome_bmp} | {header_bmp}")
        print(f"[make-installer] nsi script   : {nsi_path}")
        print(f"[make-installer] output exe   : {out_exe}")

        proc = subprocess.run(
            [str(makensis), "/V3", "/WX", str(nsi_path)],
            cwd=str(work),
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=args.timeout,
        )
        print(proc.stdout or "")
        if proc.returncode != 0:
            raise RuntimeError(f"makensis failed with exit code {proc.returncode}")

    if not out_exe.is_file() or out_exe.stat().st_size == 0:
        raise RuntimeError(f"makensis reported success but output missing: {out_exe}")

    digest = sha256_file(out_exe)
    print(f"[make-installer] built        : {out_exe} ({out_exe.stat().st_size} bytes)")
    print(f"[make-installer] sha256       : {digest}")
    if args.json_out:
        Path(args.json_out).write_text(
            json.dumps({"file": str(out_exe), "size": out_exe.stat().st_size, "sha256": digest}, indent=2) + "\n",
            encoding="utf-8",
        )
    return out_exe


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Build Prime Agent Desktop NSIS setup.exe from a portable payload.")
    p.add_argument("--version", required=True, help="Release version, e.g. 0.9.8-desktop-3")
    p.add_argument(
        "--payload-dir",
        required=True,
        help="Portable staging directory, extracted portable zip root, or portable .zip file path",
    )
    p.add_argument("--out-dir", required=True, help="Directory to write prime-agent-desktop-<version>-win-x64-setup.exe")
    p.add_argument("--makensis", default=None, help="Path to makensis.exe (optional; auto-detected otherwise)")
    p.add_argument("--icon", default=None, help="Override icon.ico path (defaults to packages/desktop/assets/icon.ico)")
    p.add_argument("--template", default=None, help="Override installer.nsi.in template path")
    p.add_argument("--keep-nsi", action="store_true", help="Write the generated .nsi script next to --out-dir")
    p.add_argument("--compressor", choices=["lzma", "zlib"], default="lzma",
                   help="NSIS compressor (non-solid): lzma = smallest (~78 MB, ~150s); zlib = fast build (~31s, ~99 MB)")
    p.add_argument("--helper", default=None, help="Override installer-helper.ps1 path")
    p.add_argument("--welcome-bmp", default=None, help="Override 164x314 24-bit welcome side BMP")
    p.add_argument("--header-bmp", default=None, help="Override 150x57 24-bit header BMP")
    p.add_argument("--json-out", default=None, help="Optional JSON file path for sha256/size metadata")
    p.add_argument("--timeout", type=int, default=900, help="makensis timeout in seconds (default: 900)")
    return p


if __name__ == "__main__":
    try:
        build_installer(build_arg_parser().parse_args())
    except Exception as exc:
        print(f"[make-installer] ERROR: {exc}", file=sys.stderr)
        sys.exit(1)
