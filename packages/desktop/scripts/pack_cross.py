#!/usr/bin/env python3
"""Cross-platform local portable package helper for Prime Agent Desktop.

Pure Python; never invokes cargo or rustc itself.
It expects an already-built `prime-agent-desktop` (or `.exe`) binary.

Examples:
  Windows:
    python scripts/pack_cross.py --platform windows --arch x64 --version 0.9.8-desktop-3 \
        --binary target/release/prime-agent-desktop.exe --out-dir dist

  macOS (.app bundle inside a tar.gz; preserves +x bit on binary):
    python scripts/pack_cross.py --platform macos --arch arm64 --version 0.9.8-desktop-3 \
        --binary target/release/prime-agent-desktop --out-dir dist --bundle-app

  Linux (portable tar.gz with top-level folder or AppDir layout):
    python scripts/pack_cross.py --platform linux --arch x64 --version 0.9.8-desktop-3 \
        --binary target/release/prime-agent-desktop --out-dir dist --format appdir
"""

from __future__ import annotations

import argparse
import fnmatch
import os
from pathlib import Path
import shutil
import tarfile
import tempfile
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_PROJECT_DIR = SCRIPT_DIR.parent

SKIP_ASSETS = {
    "gui_prefs.json",
    "theme_pref.json",
    "sidebar_prefs.json",
    "recent_workspaces.json",
    "gui-desktop-prefs.json",
}


def copy_tree_filtered(src: Path, dst: Path, skip_names=SKIP_ASSETS) -> None:
    if not src.is_dir():
        return
    dst.mkdir(parents=True, exist_ok=True)
    for entry in sorted(src.iterdir()):
        if entry.name in ("node_modules", ".git", "__pycache__") or entry.name in skip_names:
            continue
        if entry.is_dir():
            copy_tree_filtered(entry, dst / entry.name, skip_names)
        else:
            shutil.copy2(entry, dst / entry.name)


def make_plist(version: str, executable_name: str = "prime-agent-desktop") -> str:
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Prime Agent Desktop</string>
    <key>CFBundleDisplayName</key>
    <string>Prime Agent Desktop</string>
    <key>CFBundleIdentifier</key>
    <string>ai.primeagent.desktop</string>
    <key>CFBundleExecutable</key>
    <string>{executable_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{version}</string>
    <key>CFBundleVersion</key>
    <string>{version}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
</dict>
</plist>
"""


def make_appdir_launcher() -> str:
    return (
        "#!/bin/sh\n"
        'HERE="$(dirname "$(readlink -f "$0")")"\n'
        'export PATH="$HERE/usr/bin:$PATH"\n'
        'export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"\n'
        'exec "$HERE/usr/bin/prime-agent-desktop" "$@"\n'
    )


def make_desktop_entry() -> str:
    return (
        "[Desktop Entry]\n"
        "Type=Application\n"
        "Name=Prime Agent Desktop\n"
        "Exec=prime-agent-desktop\n"
        "Icon=prime-agent-desktop\n"
        "Categories=Development;Utility;\n"
        "Terminal=false\n"
    )


def write_tar_gz(src_dir: Path, out_tar: Path, arc_root_name: str) -> Path:
    """Create .tar.gz with `<arc_root_name>/...` prefix, preserving executable mode."""
    out_tar.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(out_tar, "w:gz") as tf:
        for entry in sorted(src_dir.rglob("*")):
            arc = f"{arc_root_name}/{entry.relative_to(src_dir).as_posix()}" if arc_root_name else entry.relative_to(src_dir).as_posix()
            if entry.is_dir():
                info = tarfile.TarInfo(arc + "/")
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                tf.addfile(info)
            elif entry.is_file():
                info = tf.gettarinfo(str(entry), arcname=arc)
                is_exec = os.access(entry, os.X_OK) or entry.suffix in ("", ".sh") or entry.name in ("AppRun", "prime-agent-desktop")
                info.mode = 0o755 if is_exec else 0o644
                with entry.open("rb") as fh:
                    tf.addfile(info, fh)
    return out_tar


def stage_gui_runtime(repo_root: Path, base: Path) -> None:
    gh_dist = repo_root / "packages" / "gui-host" / "dist" / "gui-host.mjs"
    if gh_dist.is_file():
        shutil.copy2(gh_dist, base / "prime-agent-gui-host.mjs")
    ca_dir = repo_root / "packages" / "coding-agent"
    if ca_dir.is_dir():
        runtime = base / "runtime"
        runtime.mkdir(parents=True, exist_ok=True)
        if (ca_dir / "package.json").is_file():
            shutil.copy2(ca_dir / "package.json", runtime / "package.json")
        copy_tree_filtered(ca_dir / "dist", runtime / "dist", skip_names=set())


def stage_common(project_dir: Path, dest_root: Path, exe_name: str) -> Path:
    dest_root.mkdir(parents=True, exist_ok=True)
    shutil.copy2(project_dir / "target" / "release" / exe_name, dest_root / exe_name)
    if (project_dir / "assets").is_dir():
        copy_tree_filtered(project_dir / "assets", dest_root / "assets")
    return dest_root


def pack_macos(project_dir: Path, repo_root: Path, version: str, arch: str, out_dir: Path, bundle_app: bool) -> Path:
    exe = "prime-agent-desktop"
    stage_name = f"prime-agent-desktop-{version}-macos-{arch}"
    work = out_dir / ".staging" / stage_name
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    if bundle_app:
        app_dir = work / "Prime Agent Desktop.app"
        macos_bin = app_dir / "Contents" / "MacOS"
        resources = app_dir / "Contents" / "Resources"
        macos_bin.mkdir(parents=True)
        resources.mkdir(parents=True)
        shutil.copy2(project_dir / "target" / "release" / exe, macos_bin / exe)
        os.chmod(macos_bin / exe, 0o755)
        (app_dir / "Contents" / "Info.plist").write_text(make_plist(version), encoding="utf-8")
        copy_tree_filtered(project_dir / "assets", resources / "assets")
        stage_gui_runtime(repo_root, resources / "runtime-root")
    else:
        base = stage_common(project_dir, work, exe)
        os.chmod(base / exe, 0o755)
        stage_gui_runtime(repo_root, base)

    out_tar = out_dir / f"{stage_name}.tar.gz"
    return write_tar_gz(work, out_tar, stage_name)


def pack_linux(project_dir: Path, repo_root: Path, version: str, arch: str, out_dir: Path, fmt: str) -> Path:
    exe = "prime-agent-desktop"
    stage_name = f"prime-agent-desktop-{version}-linux-{arch}"
    work = out_dir / ".staging" / (stage_name + "-appdir-work" if fmt == "appdir" else stage_name)
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    if fmt == "appdir":
        appdir = work / f"{stage_name}.AppDir"
        usr_bin = appdir / "usr" / "bin"
        usr_share = appdir / "usr" / "share" / "applications"
        usr_bin.mkdir(parents=True)
        usr_share.mkdir(parents=True)
        (appdir / "usr" / "lib").mkdir(parents=True)
        shutil.copy2(project_dir / "target" / "release" / exe, usr_bin / exe)
        os.chmod(usr_bin / exe, 0o755)
        payload_root = appdir / "usr" / "share" / "prime-agent-desktop"
        copy_tree_filtered(project_dir / "assets", payload_root / "assets")
        stage_gui_runtime(repo_root, payload_root)
        run_sh = appdir / "AppRun"
        run_sh.write_text(make_appdir_launcher(), encoding="utf-8")
        os.chmod(run_sh, 0o755)
        (appdir / "prime-agent-desktop.desktop").write_text(make_desktop_entry(), encoding="utf-8")
        (usr_share / "prime-agent-desktop.desktop").write_text(make_desktop_entry(), encoding="utf-8")
        out_tar = out_dir / f"{stage_name}-AppDir.tar.gz"
        return write_tar_gz(work, out_tar, "")

    base = stage_common(project_dir, work, exe)
    os.chmod(base / exe, 0o755)
    stage_gui_runtime(repo_root, base)
    out_tar = out_dir / f"{stage_name}.tar.gz"
    return write_tar_gz(work, out_tar, stage_name)


def pack_windows(project_dir: Path, repo_root: Path, version: str, arch: str, out_dir: Path) -> Path:
    exe = "prime-agent-desktop.exe"
    stage_name = f"prime-agent-desktop-{version}-win-{arch}"
    work = out_dir / ".staging" / stage_name
    if work.exists():
        shutil.rmtree(work)
    base = stage_common(project_dir, work, exe)
    stage_gui_runtime(repo_root, base)
    out_zip = out_dir / f"{stage_name}.zip"
    out_zip.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        for entry in sorted(work.rglob("*")):
            if entry.is_file():
                zf.write(entry, arcname=f"{stage_name}/{entry.relative_to(work).as_posix()}")
    return out_zip


def _dispatch(args: argparse.Namespace, project_dir: Path, repo_root: Path, out_dir: Path) -> Path:
    if args.platform == "windows":
        return pack_windows(project_dir, repo_root, args.version, args.arch, out_dir)
    if args.platform == "macos":
        return pack_macos(project_dir, repo_root, args.version, args.arch, out_dir, args.bundle_app)
    return pack_linux(project_dir, repo_root, args.version, args.arch, out_dir, args.format)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Cross-platform portable packager for Prime Agent Desktop (pure Python).")
    p.add_argument("--platform", required=True, choices=["windows", "macos", "linux"])
    p.add_argument("--arch", required=True, choices=["x64", "arm64"])
    p.add_argument("--version", required=True)
    p.add_argument("--project-dir", default=str(DEFAULT_PROJECT_DIR), help="Rust crate dir (contains target/release and assets)")
    p.add_argument("--repo-root", default=None, help="Repository root containing packages/gui-host and packages/coding-agent")
    p.add_argument("--binary", default=None, help="Override path to prebuilt prime-agent-desktop binary")
    p.add_argument("--out-dir", required=True)
    p.add_argument("--bundle-app", action="store_true", help="macOS: wrap binary inside Prime Agent Desktop.app")
    p.add_argument("--format", default="tar", choices=["tar", "appdir"], help="Linux package layout (default: tar)")
    args = p.parse_args(argv)

    project_dir = Path(args.project_dir).resolve()
    repo_root = Path(args.repo_root).resolve() if args.repo_root else project_dir.parent.parent
    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    if args.binary:
        target_name = "prime-agent-desktop.exe" if args.platform == "windows" else "prime-agent-desktop"
        src_bin = Path(args.binary).resolve()
        if not src_bin.is_file():
            raise FileNotFoundError(f"--binary not found: {src_bin}")
        with tempfile.TemporaryDirectory(prefix="pa-cross-bin-") as tmp:
            mirror = Path(tmp) / "crate"
            (mirror / "target" / "release").mkdir(parents=True)
            shutil.copy2(src_bin, mirror / "target" / "release" / target_name)
            if (project_dir / "assets").is_dir():
                shutil.copytree(project_dir / "assets", mirror / "assets")
            result = _dispatch(args, mirror, repo_root, out_dir)
    else:
        result = _dispatch(args, project_dir, repo_root, out_dir)

    print(f"[pack_cross] wrote {result} ({result.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
