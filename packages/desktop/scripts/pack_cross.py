#!/usr/bin/env python3
"""Cross-platform local portable package helper for Prime Agent Desktop.

Pure Python; never invokes cargo or rustc itself.
It expects an already-built `prime-agent-desktop` (or `.exe`) binary.

Examples:
  Windows:
    python scripts/pack_cross.py --platform windows --arch x64 --version 0.9.8-desktop-5 \
        --binary target/release/prime-agent-desktop.exe --out-dir dist \
        --emit-manifest dist/latest.json

  macOS (.app bundle inside a tar.gz; preserves +x bit and ad-hoc signs on macOS):
    python scripts/pack_cross.py --platform macos --arch arm64 --version 0.9.8-desktop-5 \
        --binary target/release/prime-agent-desktop --out-dir dist --bundle-app --adhoc-sign \
        --emit-manifest dist/latest.json

  Linux (portable tar.gz with top-level folder or AppDir layout):
    python scripts/pack_cross.py --platform linux --arch x64 --version 0.9.8-desktop-5 \
        --binary target/release/prime-agent-desktop --out-dir dist --format appdir \
        --emit-manifest dist/latest.json

macOS Artifact Architecture (.tar.gz canonical + optional --dmg):
  `pack_macos --bundle-app` produces `prime-agent-desktop-<ver>-macos-<arch>.tar.gz`
  containing `prime-agent-desktop-<ver>-macos-<arch>/Prime Agent Desktop.app`.
  Using `.tar.gz` as the canonical macOS release artifact lets BOTH the in-app
  auto-updater (`app_updater.rs` Layout B, pure tar.gz extraction with no volume
  mounting) and the Homebrew Tap Cask (`generate_homebrew_cask.py`, using
  `app "prime-agent-desktop-#{version}-macos-#{arch}/Prime Agent Desktop.app"`)
  share the exact same GitHub Release asset URL and SHA-256 from `latest.json`
  with zero duplicate upload bloat or checksum drift. Pass `--dmg` on macOS if an
  additional standalone drag-to-Applications UDZO `.dmg` disk image is desired.
"""

from __future__ import annotations

import argparse
from collections import deque
import contextlib
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform as std_platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from xml.sax.saxutils import escape as xml_escape
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_PROJECT_DIR = SCRIPT_DIR.parent
DEFAULT_RELEASE_REPO = "nkanf-dev/prime-agent-desktop"
APP_DISPLAY_NAME = "Prime Agent Desktop"
DEFAULT_BUNDLE_ID = "dev.nkanf.prime-agent-desktop"
DEFAULT_MACOS_MIN_VERSION = "13.0"
DEFAULT_APP_CATEGORY = "public.app-category.developer-tools"

SKIP_ASSETS = {
    "gui_prefs.json",
    "theme_pref.json",
    "sidebar_prefs.json",
    "recent_workspaces.json",
    "gui-desktop-prefs.json",
}

DEFAULT_SKIP_DIRS = {"node_modules", ".git", "__pycache__", ".venv"}
RUNTIME_SKIP_DIRS = {".git", "__pycache__", ".venv"}

ARCH_TO_CANONICAL = {
    "x64": "x86_64",
    "arm64": "aarch64",
}


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def detect_host_arch() -> str:
    machine = std_platform.machine().lower()
    if machine in ("arm64", "aarch64"):
        return "arm64"
    return "x64"


def detect_project_version(project_dir: Path) -> str:
    pkg_json = project_dir / "package.json"
    if pkg_json.is_file():
        try:
            data = json.loads(pkg_json.read_text(encoding="utf-8"))
            ver = str(data.get("version", "")).strip()
            if ver:
                return ver
        except Exception:
            pass
    cargo_toml = project_dir / "Cargo.toml"
    if cargo_toml.is_file():
        m = re.search(r'(?m)^version\s*=\s*"([^"]+)"', cargo_toml.read_text(encoding="utf-8"))
        if m:
            return m.group(1).strip()
    raise ValueError(f"Could not determine version from {project_dir}; pass --version explicitly")


def canonical_target_key(platform_name: str, arch: str) -> str:
    if arch not in ARCH_TO_CANONICAL:
        raise ValueError(f"Unsupported arch: {arch}")
    return f"{platform_name}-{ARCH_TO_CANONICAL[arch]}"


def _write_text_lf(path: Path, content: str) -> None:
    """Write UTF-8 text with LF newlines (compatible with Python 3.9+ including macOS /usr/bin/python3)."""
    with path.open("w", encoding="utf-8", newline="\n") as fh:
        fh.write(content)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _fs_path(path: Path | str) -> str:
    """Return an extended-length path on Windows when needed to bypass MAX_PATH (260 chars)."""
    raw = str(path)
    if os.name != "nt":
        return raw
    if raw.startswith("\\\\?\\"):
        return raw
    abs_path = os.path.abspath(raw)
    if len(abs_path) < 240:
        return abs_path
    if abs_path.startswith("\\\\"):
        return "\\\\?\\UNC\\" + abs_path[2:]
    return "\\\\?\\" + abs_path


@contextlib.contextmanager
def _temp_staging_dir(out_dir: Path, short_tag: str):
    """Create a short-prefixed staging directory and clean it up safely even with >260-char paths on Windows."""
    out_dir.mkdir(parents=True, exist_ok=True)
    tmp = tempfile.mkdtemp(prefix=f".stg-{short_tag}-", dir=out_dir)
    try:
        yield Path(tmp)
    finally:
        shutil.rmtree(_fs_path(tmp), ignore_errors=True)


def _walk_entries_sorted(root: Path) -> list[tuple[Path, str]]:
    """Walk `root` recursively (Windows long-path safe) and return sorted `(entry_path, rel_posix)` pairs."""
    root_abs = os.path.abspath(str(root))
    results: list[tuple[Path, str]] = []
    for dirpath, dirnames, filenames in os.walk(_fs_path(root_abs), followlinks=False):
        dirnames.sort()
        filenames.sort()
        clean_dir = dirpath
        if os.name == "nt" and clean_dir.startswith("\\\\?\\UNC\\"):
            clean_dir = "\\\\" + clean_dir[8:]
        elif os.name == "nt" and clean_dir.startswith("\\\\?\\"):
            clean_dir = clean_dir[4:]
        rel_dir = os.path.relpath(clean_dir, root_abs)
        for name in dirnames:
            full = Path(clean_dir) / name
            rel = name if rel_dir == "." else f"{rel_dir}/{name}"
            results.append((full, rel.replace("\\", "/")))
        for name in filenames:
            full = Path(clean_dir) / name
            rel = name if rel_dir == "." else f"{rel_dir}/{name}"
            results.append((full, rel.replace("\\", "/")))
    results.sort(key=lambda item: item[1])
    return results


def copy_tree_filtered(
    src: Path,
    dst: Path,
    skip_names: set[str] | frozenset[str] = SKIP_ASSETS,
    skip_dirs: set[str] | frozenset[str] = DEFAULT_SKIP_DIRS,
    _seen_dirs: frozenset[Path] = frozenset(),
) -> None:
    src_fs = _fs_path(src)
    if not os.path.isdir(src_fs):
        return
    try:
        resolved_src = src.resolve()
    except OSError:
        resolved_src = src
    if resolved_src in _seen_dirs:
        return
    next_seen = _seen_dirs | {resolved_src}

    os.makedirs(_fs_path(dst), exist_ok=True)
    for name in sorted(os.listdir(src_fs)):
        if name in skip_names:
            continue
        entry = src / name
        entry_fs = _fs_path(entry)
        if os.path.islink(entry_fs) and not os.path.exists(entry_fs):
            continue
        if os.path.isdir(entry_fs):
            if name in skip_dirs:
                continue
            copy_tree_filtered(entry, dst / name, skip_names=skip_names, skip_dirs=skip_dirs, _seen_dirs=next_seen)
        elif os.path.isfile(entry_fs):
            shutil.copy2(entry_fs, _fs_path(dst / name))


def make_plist(
    version: str,
    executable_name: str = "prime-agent-desktop",
    icon_name: str | None = None,
    *,
    bundle_id: str = DEFAULT_BUNDLE_ID,
    display_name: str = APP_DISPLAY_NAME,
    min_system_version: str = DEFAULT_MACOS_MIN_VERSION,
    category_type: str = DEFAULT_APP_CATEGORY,
) -> str:
    ver_xml = xml_escape(version)
    exe_xml = xml_escape(executable_name)
    name_xml = xml_escape(display_name)
    bundle_id_xml = xml_escape(bundle_id)
    min_ver_xml = xml_escape(min_system_version)
    cat_xml = xml_escape(category_type)
    icon_block = ""
    if icon_name:
        icon_block = (
            f"    <key>CFBundleIconFile</key>\n"
            f"    <string>{xml_escape(icon_name)}</string>\n"
        )
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
        '<plist version="1.0">\n'
        "<dict>\n"
        "    <key>CFBundleInfoDictionaryVersion</key>\n"
        "    <string>6.0</string>\n"
        "    <key>CFBundleName</key>\n"
        f"    <string>{name_xml}</string>\n"
        "    <key>CFBundleDisplayName</key>\n"
        f"    <string>{name_xml}</string>\n"
        "    <key>CFBundleIdentifier</key>\n"
        f"    <string>{bundle_id_xml}</string>\n"
        "    <key>CFBundleExecutable</key>\n"
        f"    <string>{exe_xml}</string>\n"
        f"{icon_block}"
        "    <key>CFBundlePackageType</key>\n"
        "    <string>APPL</string>\n"
        "    <key>CFBundleShortVersionString</key>\n"
        f"    <string>{ver_xml}</string>\n"
        "    <key>CFBundleVersion</key>\n"
        f"    <string>{ver_xml}</string>\n"
        "    <key>LSApplicationCategoryType</key>\n"
        f"    <string>{cat_xml}</string>\n"
        "    <key>LSMinimumSystemVersion</key>\n"
        f"    <string>{min_ver_xml}</string>\n"
        "    <key>NSPrincipalClass</key>\n"
        "    <string>NSApplication</string>\n"
        "    <key>NSHighResolutionCapable</key>\n"
        "    <true/>\n"
        "    <key>NSSupportsAutomaticGraphicsSwitching</key>\n"
        "    <true/>\n"
        "</dict>\n"
        "</plist>\n"
    )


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


def _has_shebang(entry: Path) -> bool:
    try:
        with entry.open("rb") as fh:
            return fh.read(2) == b"#!"
    except OSError:
        return False


def _is_tar_executable(entry: Path) -> bool:
    if entry.name in ("AppRun", "prime-agent-desktop", "node"):
        return True
    if entry.parent.name in ("MacOS", "bin", ".bin"):
        return True
    if entry.suffix in (".sh", ".command"):
        return True
    if os.name != "nt" and os.access(entry, os.X_OK):
        return True
    return _has_shebang(entry)


def write_tar_gz(src_dir: Path, out_tar: Path, arc_root_name: str) -> Path:
    """Create .tar.gz with `<arc_root_name>/...` prefix, preserving symlinks, mtimes, and executable mode."""
    out_tar.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(out_tar, "w:gz") as tf:
        for entry, rel_posix in _walk_entries_sorted(src_dir):
            entry_fs = _fs_path(entry)
            arc = f"{arc_root_name}/{rel_posix}" if arc_root_name else rel_posix
            if os.path.islink(entry_fs):
                info = tarfile.TarInfo(arc)
                info.type = tarfile.SYMTYPE
                info.linkname = os.readlink(entry_fs)
                info.mode = 0o777
                info.mtime = int(os.lstat(entry_fs).st_mtime)
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                tf.addfile(info)
            elif os.path.isdir(entry_fs):
                info = tarfile.TarInfo(arc + "/")
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                info.mtime = int(os.lstat(entry_fs).st_mtime)
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                tf.addfile(info)
            elif os.path.isfile(entry_fs):
                info = tf.gettarinfo(entry_fs, arcname=arc)
                info.mode = 0o755 if _is_tar_executable(Path(entry_fs)) else 0o644
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                with open(entry_fs, "rb") as fh:
                    tf.addfile(info, fh)
    return out_tar


def _count_node_modules_packages(nm_dir: Path) -> int:
    if not nm_dir.is_dir():
        return 0
    count = 0
    for entry in nm_dir.iterdir():
        if not entry.is_dir() or entry.name.startswith("."):
            continue
        if entry.name.startswith("@"):
            for sub in entry.iterdir():
                if sub.is_dir():
                    count += 1
        else:
            count += 1
    return count


def _collect_workspace_and_npm_deps(repo_root: Path, dest_node_modules: Path) -> int:
    """Port of pack-portable.mjs transitive workspace + node_modules collector."""
    ca_dir = repo_root / "packages" / "coding-agent"
    workspace_dirs = [
        ca_dir,
        repo_root / "packages" / "ai",
        repo_root / "packages" / "agent",
        repo_root / "packages" / "tui",
    ]
    workspace_by_name: dict[str, Path] = {}
    for d in workspace_dirs:
        pj = d / "package.json"
        if pj.is_file():
            try:
                pkg = json.loads(pj.read_text(encoding="utf-8"))
                name = pkg.get("name")
                if isinstance(name, str) and name:
                    workspace_by_name[name] = d
            except Exception:
                pass

    def resolve_pkg_dir(pkg_name: str, from_dirs: list[Path]) -> Path | None:
        parts = pkg_name.split("/")
        for base in from_dirs:
            cand = base / "node_modules" / Path(*parts)
            if (cand / "package.json").is_file():
                return cand.resolve()
        root_cand = repo_root / "node_modules" / Path(*parts)
        if (root_cand / "package.json").is_file():
            return root_cand.resolve()
        return None

    root_name = "@earendil-works/pi-coding-agent"
    ca_pkg_path = ca_dir / "package.json"
    if ca_pkg_path.is_file():
        try:
            root_name = json.loads(ca_pkg_path.read_text(encoding="utf-8")).get("name") or root_name
        except Exception:
            pass

    collected: set[str] = set()
    queue: deque[tuple[str, Path]] = deque([(root_name, ca_dir)])
    while queue:
        key, from_dir = queue.popleft()
        if key in collected:
            continue
        collected.add(key)

        pkg_dir = workspace_by_name.get(key) or resolve_pkg_dir(key, [from_dir])
        if not pkg_dir:
            print(f"[pack_cross] WARNING: cannot resolve dependency {key} (from {from_dir})", file=sys.stderr)
            continue

        pkg_json_path = (workspace_by_name.get(key) or pkg_dir) / "package.json"
        if not pkg_json_path.is_file():
            continue
        try:
            pkg = json.loads(pkg_json_path.read_text(encoding="utf-8"))
        except Exception as exc:
            print(f"[pack_cross] WARNING: failed reading {pkg_json_path}: {exc}", file=sys.stderr)
            continue

        dst = dest_node_modules / Path(*key.split("/"))
        copy_tree_filtered(pkg_dir, dst, skip_names=set(), skip_dirs=DEFAULT_SKIP_DIRS)

        deps = pkg.get("dependencies") or {}
        opt_deps = pkg.get("optionalDependencies") or {}
        all_deps = {**deps, **opt_deps}
        for dep_name in all_deps:
            resolved_dep = workspace_by_name.get(dep_name) or resolve_pkg_dir(dep_name, [pkg_dir])
            if not resolved_dep:
                if dep_name in opt_deps and dep_name not in deps:
                    continue
                print(f"[pack_cross] WARNING: missing dep {dep_name} required by {key}", file=sys.stderr)
            queue.append((dep_name, pkg_dir))

    return len(collected)


def stage_gui_runtime(
    repo_root: Path,
    base: Path,
    *,
    with_runtime: bool | None = None,
    runtime_dir: Path | None = None,
) -> dict[str, object]:
    """Stage gui-host, coding-agent runtime, prime-agent-runtime, and transitive node_modules.

    Matches pack-portable.mjs so macOS & Linux bundles are genuinely self-contained.
    """
    if with_runtime is False:
        return {"included": False, "deps_count": 0}

    if runtime_dir is not None:
        if not runtime_dir.is_dir():
            raise FileNotFoundError(f"--runtime-dir not found: {runtime_dir}")
        base.mkdir(parents=True, exist_ok=True)
        staged_gh = runtime_dir / "prime-agent-gui-host.mjs"
        if staged_gh.is_file():
            shutil.copy2(staged_gh, base / "prime-agent-gui-host.mjs")

        staged_rt = runtime_dir / "runtime"
        if staged_rt.is_dir():
            copy_tree_filtered(staged_rt, base / "runtime", skip_names=set(), skip_dirs=RUNTIME_SKIP_DIRS)
        elif (runtime_dir / "dist").is_dir() and (runtime_dir / "package.json").is_file():
            copy_tree_filtered(runtime_dir, base / "runtime", skip_names=set(), skip_dirs=RUNTIME_SKIP_DIRS)

        staged_nm = runtime_dir / "node_modules"
        deps_count = 0
        if staged_nm.is_dir():
            copy_tree_filtered(staged_nm, base / "node_modules", skip_names=set(), skip_dirs=RUNTIME_SKIP_DIRS)
            deps_count = _count_node_modules_packages(base / "node_modules")
        elif (base / "runtime" / "node_modules").is_dir():
            deps_count = _count_node_modules_packages(base / "runtime" / "node_modules")

        staged_py_rt = runtime_dir / "prime-agent-runtime"
        if staged_py_rt.is_dir() and not (base / "runtime" / "prime-agent-runtime").exists():
            copy_tree_filtered(
                staged_py_rt,
                base / "runtime" / "prime-agent-runtime",
                skip_names=set(),
                skip_dirs=DEFAULT_SKIP_DIRS,
            )

        return {"included": True, "deps_count": deps_count}

    gh_dist = repo_root / "packages" / "gui-host" / "dist" / "gui-host.mjs"
    ca_dir = repo_root / "packages" / "coding-agent"
    ca_dist = ca_dir / "dist"
    has_built = gh_dist.is_file() or ca_dist.is_dir()

    if not has_built:
        if with_runtime is True:
            raise FileNotFoundError(
                f"--with-runtime requested, but neither {gh_dist} nor {ca_dist} exists"
            )
        print(
            f"[pack_cross] built runtime assets not found under {repo_root}; skipping runtime staging",
            file=sys.stderr,
        )
        return {"included": False, "deps_count": 0}

    base.mkdir(parents=True, exist_ok=True)
    if gh_dist.is_file():
        shutil.copy2(gh_dist, base / "prime-agent-gui-host.mjs")

    deps_count = 0
    if ca_dir.is_dir():
        runtime = base / "runtime"
        runtime.mkdir(parents=True, exist_ok=True)
        if (ca_dir / "package.json").is_file():
            shutil.copy2(ca_dir / "package.json", runtime / "package.json")
        if ca_dist.is_dir():
            copy_tree_filtered(ca_dist, runtime / "dist", skip_names=set(), skip_dirs=DEFAULT_SKIP_DIRS)
        if (ca_dir / "skills").is_dir():
            copy_tree_filtered(ca_dir / "skills", runtime / "skills", skip_names=set(), skip_dirs=DEFAULT_SKIP_DIRS)

        root_py_rt = repo_root / "prime-agent-runtime"
        if root_py_rt.is_dir():
            copy_tree_filtered(
                root_py_rt,
                runtime / "prime-agent-runtime",
                skip_names=set(),
                skip_dirs=DEFAULT_SKIP_DIRS,
            )

        deps_count = _collect_workspace_and_npm_deps(repo_root, base / "node_modules")

    return {"included": True, "deps_count": deps_count}


def write_bundle_manifest(
    dest_dir: Path,
    *,
    name: str,
    version: str,
    platform_name: str,
    arch: str,
    layout: str,
    binary_rel: str,
    packaged_at: str,
    runtime_info: dict[str, object],
) -> Path:
    dest_dir.mkdir(parents=True, exist_ok=True)
    manifest = {
        "name": name,
        "version": version,
        "platform": platform_name,
        "arch": arch,
        "target": canonical_target_key(platform_name, arch),
        "packaged_at": packaged_at,
        "layout": layout,
        "binary": binary_rel,
        "runtime_included": bool(runtime_info.get("included", False)),
        "runtime_deps_count": int(runtime_info.get("deps_count", 0)),
    }
    out = dest_dir / "bundle-manifest.json"
    _write_text_lf(out, json.dumps(manifest, indent=2) + "\n")
    return out


def find_icns(project_dir: Path, explicit_icns: Path | None) -> Path | None:
    if explicit_icns is not None:
        if not explicit_icns.is_file():
            raise FileNotFoundError(f"--icns file not found: {explicit_icns}")
        return explicit_icns
    for cand in (
        project_dir / "assets" / "AppIcon.icns",
        project_dir / "assets" / "icon.icns",
        project_dir / "assets" / "prime-agent-desktop.icns",
    ):
        if cand.is_file():
            return cand
    return None


def stage_common(project_dir: Path, binary_path: Path, dest_root: Path, exe_name: str) -> Path:
    dest_root.mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary_path, dest_root / exe_name)
    if (project_dir / "assets").is_dir():
        copy_tree_filtered(project_dir / "assets", dest_root / "assets")
    return dest_root


def adhoc_sign_app_bundle(
    app_dir: Path,
    *,
    adhoc_sign: bool | None = None,
) -> bool:
    """Apply an ad-hoc Mach-O signature (`codesign --force --deep --sign -`) to a `.app` bundle.

    - `adhoc_sign=False`: never sign.
    - `adhoc_sign=True`: require macOS `codesign` and fail loudly if unavailable or verification fails.
    - `adhoc_sign=None` (default): automatically ad-hoc sign when running on macOS with `codesign`
      available (required on Apple Silicon for sealed `.app` execution), and skip when cross-packaging
      on Windows or Linux.
    """
    if adhoc_sign is False:
        return False

    is_macos_host = sys.platform == "darwin"
    codesign_bin = shutil.which("codesign") if is_macos_host else None
    if not is_macos_host or not codesign_bin:
        if adhoc_sign is True:
            raise RuntimeError(
                f"--adhoc-sign requires macOS with 'codesign' on PATH (host={sys.platform!r})"
            )
        return False

    sign_proc = subprocess.run(
        [codesign_bin, "--force", "--deep", "--sign", "-", str(app_dir)],
        capture_output=True,
        text=True,
        check=False,
    )
    if sign_proc.returncode != 0:
        detail = (sign_proc.stderr or sign_proc.stdout or "").strip()
        raise RuntimeError(f"Ad-hoc codesign failed for {app_dir}: {detail}")

    verify_proc = subprocess.run(
        [codesign_bin, "--verify", "--deep", "--strict", str(app_dir)],
        capture_output=True,
        text=True,
        check=False,
    )
    if verify_proc.returncode != 0:
        detail = (verify_proc.stderr or verify_proc.stdout or "").strip()
        raise RuntimeError(f"Ad-hoc codesign verification failed for {app_dir}: {detail}")

    print(f"[pack_cross] ad-hoc signed and verified {app_dir.name}")
    return True


def build_macos_dmg(
    app_dir: Path,
    out_dmg: Path,
    *,
    volume_name: str = APP_DISPLAY_NAME,
) -> Path:
    """Create an optional compressed UDZO `.dmg` containing `<App>.app` and an `/Applications` link."""
    if not app_dir.is_dir():
        raise FileNotFoundError(f"App bundle directory not found: {app_dir}")
    if sys.platform != "darwin":
        raise RuntimeError(f"--dmg requires macOS 'hdiutil' (host={sys.platform!r})")
    hdiutil_bin = shutil.which("hdiutil")
    if not hdiutil_bin:
        raise RuntimeError("--dmg requires 'hdiutil' on PATH")

    out_dmg.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".dmg-stage-", dir=out_dmg.parent) as dmg_tmp:
        dmg_root = Path(dmg_tmp) / "root"
        dmg_root.mkdir(parents=True, exist_ok=True)
        shutil.copytree(app_dir, dmg_root / app_dir.name, symlinks=True)
        (dmg_root / "Applications").symlink_to("/Applications")

        proc = subprocess.run(
            [
                hdiutil_bin,
                "create",
                "-volname",
                volume_name,
                "-srcfolder",
                str(dmg_root),
                "-ov",
                "-format",
                "UDZO",
                str(out_dmg),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout or "").strip()
            raise RuntimeError(f"hdiutil create failed for {out_dmg}: {detail}")

    return out_dmg


def pack_macos(
    project_dir: Path,
    repo_root: Path,
    binary_path: Path,
    version: str,
    arch: str,
    out_dir: Path,
    bundle_app: bool,
    *,
    with_runtime: bool | None,
    runtime_dir: Path | None,
    icns_path: Path | None,
    packaged_at: str,
    bundle_id: str = DEFAULT_BUNDLE_ID,
    min_macos_version: str = DEFAULT_MACOS_MIN_VERSION,
    adhoc_sign: bool | None = None,
    build_dmg: bool = False,
) -> Path:
    if build_dmg and not bundle_app:
        raise ValueError("--dmg requires --bundle-app so the disk image contains Prime Agent Desktop.app")

    exe = "prime-agent-desktop"
    stage_name = f"prime-agent-desktop-{version}-macos-{arch}"
    with _temp_staging_dir(out_dir, f"mac-{arch}") as work:
        app_dir: Path | None = None
        if bundle_app:
            app_dir = work / f"{APP_DISPLAY_NAME}.app"
            macos_bin = app_dir / "Contents" / "MacOS"
            resources = app_dir / "Contents" / "Resources"
            macos_bin.mkdir(parents=True)
            resources.mkdir(parents=True)

            shutil.copy2(binary_path, macos_bin / exe)
            os.chmod(macos_bin / exe, 0o755)

            found_icns = find_icns(project_dir, icns_path)
            icon_key: str | None = None
            if found_icns is not None:
                shutil.copy2(found_icns, resources / "AppIcon.icns")
                icon_key = "AppIcon"

            _write_text_lf(
                app_dir / "Contents" / "Info.plist",
                make_plist(
                    version,
                    executable_name=exe,
                    icon_name=icon_key,
                    bundle_id=bundle_id,
                    min_system_version=min_macos_version,
                ),
            )
            if (project_dir / "assets").is_dir():
                copy_tree_filtered(project_dir / "assets", resources / "assets")
            runtime_info = stage_gui_runtime(
                repo_root,
                resources / "runtime-root",
                with_runtime=with_runtime,
                runtime_dir=runtime_dir,
            )
            write_bundle_manifest(
                resources,
                name=stage_name,
                version=version,
                platform_name="macos",
                arch=arch,
                layout="macos-app",
                binary_rel=f"Contents/MacOS/{exe}",
                packaged_at=packaged_at,
                runtime_info=runtime_info,
            )
            # Sign LAST after all Contents/Resources files (including bundle-manifest.json)
            # are finalized so `Contents/_CodeSignature/CodeResources` remains valid.
            adhoc_sign_app_bundle(app_dir, adhoc_sign=adhoc_sign)
        else:
            base = stage_common(project_dir, binary_path, work, exe)
            os.chmod(base / exe, 0o755)
            runtime_info = stage_gui_runtime(
                repo_root,
                base,
                with_runtime=with_runtime,
                runtime_dir=runtime_dir,
            )
            write_bundle_manifest(
                base,
                name=stage_name,
                version=version,
                platform_name="macos",
                arch=arch,
                layout="macos-tar",
                binary_rel=exe,
                packaged_at=packaged_at,
                runtime_info=runtime_info,
            )

        out_tar = out_dir / f"{stage_name}.tar.gz"
        tar_result = write_tar_gz(work, out_tar, stage_name)

        if build_dmg and app_dir is not None:
            out_dmg = out_dir / f"{stage_name}.dmg"
            build_macos_dmg(app_dir, out_dmg)
            dmg_sha256 = sha256_file(out_dmg)
            print(f"[pack_cross] wrote {out_dmg} ({out_dmg.stat().st_size} bytes)")
            print(f"[pack_cross] dmg sha256: {dmg_sha256}")

        return tar_result


def pack_linux(
    project_dir: Path,
    repo_root: Path,
    binary_path: Path,
    version: str,
    arch: str,
    out_dir: Path,
    fmt: str,
    *,
    with_runtime: bool | None,
    runtime_dir: Path | None,
    packaged_at: str,
) -> Path:
    exe = "prime-agent-desktop"
    stage_name = f"prime-agent-desktop-{version}-linux-{arch}"
    with _temp_staging_dir(out_dir, f"lin-{arch}") as work:
        if fmt == "appdir":
            appdir = work / f"{stage_name}.AppDir"
            usr_bin = appdir / "usr" / "bin"
            usr_apps = appdir / "usr" / "share" / "applications"
            usr_icons = appdir / "usr" / "share" / "icons" / "hicolor" / "256x256" / "apps"
            payload_root = appdir / "usr" / "share" / "prime-agent-desktop"

            usr_bin.mkdir(parents=True)
            usr_apps.mkdir(parents=True)
            (appdir / "usr" / "lib").mkdir(parents=True)
            payload_root.mkdir(parents=True)

            shutil.copy2(binary_path, usr_bin / exe)
            os.chmod(usr_bin / exe, 0o755)

            if (project_dir / "assets").is_dir():
                copy_tree_filtered(project_dir / "assets", payload_root / "assets")

            icon_src = project_dir / "assets" / "icon-raw.png"
            if icon_src.is_file():
                usr_icons.mkdir(parents=True, exist_ok=True)
                shutil.copy2(icon_src, appdir / "prime-agent-desktop.png")
                shutil.copy2(icon_src, usr_icons / "prime-agent-desktop.png")

            runtime_info = stage_gui_runtime(
                repo_root,
                payload_root,
                with_runtime=with_runtime,
                runtime_dir=runtime_dir,
            )
            write_bundle_manifest(
                payload_root,
                name=stage_name,
                version=version,
                platform_name="linux",
                arch=arch,
                layout="linux-appdir",
                binary_rel=f"usr/bin/{exe}",
                packaged_at=packaged_at,
                runtime_info=runtime_info,
            )

            run_sh = appdir / "AppRun"
            _write_text_lf(run_sh, make_appdir_launcher())
            os.chmod(run_sh, 0o755)
            desktop_entry = make_desktop_entry()
            _write_text_lf(appdir / "prime-agent-desktop.desktop", desktop_entry)
            _write_text_lf(usr_apps / "prime-agent-desktop.desktop", desktop_entry)

            out_tar = out_dir / f"{stage_name}-AppDir.tar.gz"
            return write_tar_gz(work, out_tar, "")

        base = stage_common(project_dir, binary_path, work, exe)
        os.chmod(base / exe, 0o755)
        runtime_info = stage_gui_runtime(
            repo_root,
            base,
            with_runtime=with_runtime,
            runtime_dir=runtime_dir,
        )
        write_bundle_manifest(
            base,
            name=stage_name,
            version=version,
            platform_name="linux",
            arch=arch,
            layout="linux-tar",
            binary_rel=exe,
            packaged_at=packaged_at,
            runtime_info=runtime_info,
        )
        out_tar = out_dir / f"{stage_name}.tar.gz"
        return write_tar_gz(work, out_tar, stage_name)


def pack_windows(
    project_dir: Path,
    repo_root: Path,
    binary_path: Path,
    version: str,
    arch: str,
    out_dir: Path,
    *,
    with_runtime: bool | None,
    runtime_dir: Path | None,
    packaged_at: str,
) -> Path:
    exe = "prime-agent-desktop.exe"
    stage_name = f"prime-agent-desktop-{version}-win-{arch}"
    with _temp_staging_dir(out_dir, f"win-{arch}") as work:
        base = stage_common(project_dir, binary_path, work, exe)
        runtime_info = stage_gui_runtime(
            repo_root,
            base,
            with_runtime=with_runtime,
            runtime_dir=runtime_dir,
        )
        write_bundle_manifest(
            base,
            name=stage_name,
            version=version,
            platform_name="windows",
            arch=arch,
            layout="windows-zip",
            binary_rel=exe,
            packaged_at=packaged_at,
            runtime_info=runtime_info,
        )
        out_zip = out_dir / f"{stage_name}.zip"
        out_zip.parent.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
            for entry, rel_posix in _walk_entries_sorted(work):
                entry_fs = _fs_path(entry)
                if os.path.isfile(entry_fs):
                    zf.write(entry_fs, arcname=f"{stage_name}/{rel_posix}")
        return out_zip


def emit_or_merge_latest_manifest(
    manifest_path: Path,
    *,
    version: str,
    platform_name: str,
    arch: str,
    archive_path: Path,
    archive_sha256: str,
    published_at: str,
    download_url: str | None = None,
    release_url_base: str | None = None,
    release_repo: str = DEFAULT_RELEASE_REPO,
    tag: str | None = None,
    notes: str | None = None,
) -> dict[str, object]:
    """Write or merge a backward-compatible multi-platform latest.json manifest.

    Preserves top-level Windows x64 `url`/`sha256` for legacy Windows auto-updaters
    while populating `platforms["<os>-<arch>"] = { url, sha256, format }`.
    Release tags in `nkanf-dev/prime-agent-desktop` match bare `<version>` by default
    (e.g. `0.9.8-desktop-5`, `0.9.9`), unless `--tag` or an existing manifest overrides it.
    """
    existing: dict[str, object] = {}
    if manifest_path.is_file():
        try:
            loaded = json.loads(manifest_path.read_text(encoding="utf-8"))
            if isinstance(loaded, dict) and loaded.get("version") == version:
                existing = loaded
        except Exception:
            existing = {}

    default_tag = version
    resolved_tag = (
        tag.strip()
        if isinstance(tag, str) and tag.strip()
        else str(existing.get("tag") or default_tag)
    )
    resolved_notes = (
        notes
        if notes is not None
        else str(existing.get("notes") or "")
    )
    resolved_published = str(existing.get("published_at") or published_at)
    resolved_repo = (release_repo or DEFAULT_RELEASE_REPO).strip().strip("/")

    if download_url and download_url.strip():
        resolved_url = download_url.strip()
    elif release_url_base and release_url_base.strip():
        resolved_url = f"{release_url_base.strip().rstrip('/')}/{archive_path.name}"
    else:
        resolved_url = (
            f"https://github.com/{resolved_repo}/releases/download/"
            f"{resolved_tag}/{archive_path.name}"
        )

    archive_format = "zip" if archive_path.name.endswith(".zip") else "tar.gz"
    target_key = canonical_target_key(platform_name, arch)

    platforms_raw = existing.get("platforms")
    platforms: dict[str, object] = dict(platforms_raw) if isinstance(platforms_raw, dict) else {}
    platforms[target_key] = {
        "url": resolved_url,
        "sha256": archive_sha256,
        "format": archive_format,
    }

    manifest: dict[str, object] = {
        "version": version,
        "tag": resolved_tag,
        "published_at": resolved_published,
        "notes": resolved_notes,
    }

    # Top-level url/sha256 is reserved exclusively for Windows x86_64 backward compatibility.
    if target_key == "windows-x86_64":
        manifest["url"] = resolved_url
        manifest["sha256"] = archive_sha256
    else:
        if isinstance(existing.get("url"), str) and existing["url"]:
            manifest["url"] = existing["url"]
        if isinstance(existing.get("sha256"), str) and existing["sha256"]:
            manifest["sha256"] = existing["sha256"]

    manifest["platforms"] = platforms

    manifest_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_fd, tmp_name = tempfile.mkstemp(prefix=".latest-json-", suffix=".tmp", dir=manifest_path.parent)
    try:
        with os.fdopen(tmp_fd, "w", encoding="utf-8", newline="\n") as fh:
            json.dump(manifest, fh, indent=2)
            fh.write("\n")
        os.replace(tmp_name, manifest_path)
    except Exception:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise

    return manifest


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="Cross-platform portable packager for Prime Agent Desktop (pure Python).")
    p.add_argument("--platform", required=True, choices=["windows", "macos", "linux"])
    p.add_argument("--arch", default=None, choices=["x64", "arm64"], help="Target arch (default: host arch)")
    p.add_argument("--version", default=None, help="Release version (default: package.json / Cargo.toml version)")
    p.add_argument("--project-dir", default=str(DEFAULT_PROJECT_DIR), help="Rust crate dir (contains target/release and assets)")
    p.add_argument("--repo-root", default=None, help="Repository root containing packages/gui-host and packages/coding-agent")
    p.add_argument("--binary", default=None, help="Override path to prebuilt prime-agent-desktop binary")
    p.add_argument("--out-dir", default=None, help="Output directory (default: <project-dir>/release)")
    p.add_argument("--bundle-app", action="store_true", help="macOS: wrap binary inside Prime Agent Desktop.app")
    p.add_argument(
        "--bundle-id",
        default=DEFAULT_BUNDLE_ID,
        help=f"macOS: CFBundleIdentifier for Info.plist (default: {DEFAULT_BUNDLE_ID})",
    )
    p.add_argument(
        "--min-macos-version",
        default=DEFAULT_MACOS_MIN_VERSION,
        help=f"macOS: LSMinimumSystemVersion for Info.plist (default: {DEFAULT_MACOS_MIN_VERSION})",
    )
    sign_group = p.add_mutually_exclusive_group()
    sign_group.add_argument(
        "--adhoc-sign",
        dest="adhoc_sign",
        action="store_true",
        default=None,
        help="macOS: run ad-hoc `codesign --force --deep --sign -` on the .app bundle (auto on macOS host by default)",
    )
    sign_group.add_argument(
        "--no-adhoc-sign",
        dest="adhoc_sign",
        action="store_false",
        help="macOS: disable automatic ad-hoc code signing even when running on macOS",
    )
    p.add_argument(
        "--dmg",
        action="store_true",
        help="macOS: also build an optional UDZO .dmg via hdiutil (requires macOS + --bundle-app; latest.json stays .tar.gz)",
    )
    p.add_argument("--format", default="tar", choices=["tar", "appdir"], help="Linux package layout (default: tar)")
    p.add_argument("--icns", default=None, help="macOS: optional path to .icns icon file for Contents/Resources/AppIcon.icns")

    rt_group = p.add_mutually_exclusive_group()
    rt_group.add_argument(
        "--with-runtime",
        dest="with_runtime",
        action="store_true",
        default=None,
        help="Stage gui-host, coding-agent runtime, prime-agent-runtime, and transitive node_modules (default: auto when built)",
    )
    rt_group.add_argument(
        "--skip-runtime",
        dest="with_runtime",
        action="store_false",
        help="Skip staging gui-host/coding-agent runtime (fast dry-run)",
    )
    p.add_argument(
        "--runtime-dir",
        default=None,
        help="Use pre-staged runtime directory (e.g. from pack-portable.mjs) instead of collecting from repo",
    )

    p.add_argument(
        "--emit-manifest",
        default=None,
        help="Write or merge archive entry into a multi-platform latest.json at this path",
    )
    p.add_argument("--download-url", default=None, help="Explicit HTTPS download URL for --emit-manifest")
    p.add_argument("--release-url-base", default=None, help="Base HTTPS URL joined with archive filename for --emit-manifest")
    p.add_argument(
        "--repo",
        default=DEFAULT_RELEASE_REPO,
        help=f"GitHub owner/repo for default --emit-manifest URLs (default: {DEFAULT_RELEASE_REPO})",
    )
    p.add_argument("--tag", default=None, help="Release tag for --emit-manifest (default: <version>)")
    p.add_argument("--notes", default=None, help="Release notes for --emit-manifest")
    args = p.parse_args(argv)

    project_dir = Path(args.project_dir).resolve()
    repo_root = Path(args.repo_root).resolve() if args.repo_root else project_dir.parent.parent
    out_dir = Path(args.out_dir).resolve() if args.out_dir else (project_dir / "release").resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    arch = args.arch or detect_host_arch()
    version = args.version or detect_project_version(project_dir)
    exe_name = "prime-agent-desktop.exe" if args.platform == "windows" else "prime-agent-desktop"
    binary_path = Path(args.binary).resolve() if args.binary else (project_dir / "target" / "release" / exe_name)
    if not binary_path.is_file():
        raise FileNotFoundError(f"Binary not found: {binary_path}")

    runtime_dir = Path(args.runtime_dir).resolve() if args.runtime_dir else None
    icns_path = Path(args.icns).resolve() if args.icns else None
    packaged_at = utc_now_iso()

    if args.platform == "windows":
        result = pack_windows(
            project_dir,
            repo_root,
            binary_path,
            version,
            arch,
            out_dir,
            with_runtime=args.with_runtime,
            runtime_dir=runtime_dir,
            packaged_at=packaged_at,
        )
    elif args.platform == "macos":
        result = pack_macos(
            project_dir,
            repo_root,
            binary_path,
            version,
            arch,
            out_dir,
            args.bundle_app,
            with_runtime=args.with_runtime,
            runtime_dir=runtime_dir,
            icns_path=icns_path,
            packaged_at=packaged_at,
            bundle_id=args.bundle_id,
            min_macos_version=args.min_macos_version,
            adhoc_sign=args.adhoc_sign,
            build_dmg=args.dmg,
        )
    else:
        result = pack_linux(
            project_dir,
            repo_root,
            binary_path,
            version,
            arch,
            out_dir,
            args.format,
            with_runtime=args.with_runtime,
            runtime_dir=runtime_dir,
            packaged_at=packaged_at,
        )

    archive_sha256 = sha256_file(result)
    print(f"[pack_cross] wrote {result} ({result.stat().st_size} bytes)")
    print(f"[pack_cross] sha256: {archive_sha256}")

    if args.emit_manifest:
        manifest_path = Path(args.emit_manifest).resolve()
        emit_or_merge_latest_manifest(
            manifest_path,
            version=version,
            platform_name=args.platform,
            arch=arch,
            archive_path=result,
            archive_sha256=archive_sha256,
            published_at=packaged_at,
            download_url=args.download_url,
            release_url_base=args.release_url_base,
            release_repo=args.repo,
            tag=args.tag,
            notes=args.notes,
        )
        print(f"[pack_cross] updated manifest {manifest_path} ({canonical_target_key(args.platform, arch)})")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
