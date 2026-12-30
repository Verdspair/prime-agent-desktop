#!/usr/bin/env python3
"""Generate Homebrew Tap Cask (`Casks/prime-agent-desktop.rb`) for Prime Agent Desktop.

Targets `nkanf-dev/homebrew-tap` (`brew install --cask nkanf-dev/tap/prime-agent-desktop`).
Consumes the exact same `prime-agent-desktop-<ver>-macos-<arch>.tar.gz` GitHub Release
archive and SHA-256 checksums recorded in `latest.json` by `pack_cross.py`.

Safety:
  - Pure file generator: NEVER invokes `git commit`, `git push`, or `gh release`.
  - `--update-tap-dir <path>` only writes files inside an explicitly passed local clone
    directory (`Casks/prime-agent-desktop.rb` and `README.md` with LF line endings).

Examples:
  From `latest.json` emitted by `pack_cross.py`:
    python scripts/generate_homebrew_cask.py \
        --latest-json dist/latest.json \
        --out dist/Casks/prime-agent-desktop.rb

  Explicit arm64-only release:
    python scripts/generate_homebrew_cask.py \
        --version 0.9.8-desktop-5 \
        --arm64-sha256 <64-hex-sha256> \
        --out dist/Casks/prime-agent-desktop.rb

  Explicit dual-arch (Apple Silicon + Intel) release:
    python scripts/generate_homebrew_cask.py \
        --version 0.9.8-desktop-5 \
        --arm64-sha256 <arm64-sha256> \
        --x64-sha256 <x64-sha256> \
        --out dist/Casks/prime-agent-desktop.rb
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import sys

DEFAULT_RELEASE_REPO = "nkanf-dev/prime-agent-desktop"
DEFAULT_TAP_SLUG = "nkanf-dev/tap"
DEFAULT_CASK_TOKEN = "prime-agent-desktop"
DEFAULT_APP_NAME = "Prime Agent Desktop"
DEFAULT_BUNDLE_ID = "dev.nkanf.prime-agent-desktop"
DEFAULT_DESC = "Native Rust and GPUI desktop client for Prime Agent"
DEFAULT_MACOS_SYMBOL = "ventura"

MACOS_VERSION_TO_SYMBOL: dict[str, str] = {
    "11": "big_sur",
    "11.0": "big_sur",
    "big_sur": "big_sur",
    "12": "monterey",
    "12.0": "monterey",
    "monterey": "monterey",
    "13": "ventura",
    "13.0": "ventura",
    "ventura": "ventura",
    "14": "sonoma",
    "14.0": "sonoma",
    "sonoma": "sonoma",
    "15": "sequoia",
    "15.0": "sequoia",
    "sequoia": "sequoia",
    "26": "tahoe",
    "26.0": "tahoe",
    "tahoe": "tahoe",
}

ARM64_MANIFEST_KEYS = ("macos-aarch64", "macos-arm64", "darwin-arm64", "darwin-aarch64")
X64_MANIFEST_KEYS = ("macos-x86_64", "macos-x64", "darwin-x64", "darwin-x86_64")

_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
_VERSION_RE = re.compile(r"^[0-9][A-Za-z0-9._+-]*$")
_REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
_SYMBOL_RE = re.compile(r"^[a-z][a-z0-9_]*$")
_GH_DOWNLOAD_URL_RE = re.compile(
    r"^https://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/releases/download/([^/]+)/([^/?#]+)$"
)


def normalize_sha256(value: str, *, field_name: str = "sha256") -> str:
    cleaned = value.strip().lower()
    if not _SHA256_RE.match(cleaned):
        raise ValueError(f"Invalid {field_name}: expected 64 hex chars, got {value!r}")
    return cleaned


def normalize_version(raw_version: str) -> str:
    cleaned = raw_version.strip()
    if cleaned.startswith("v") and len(cleaned) > 1 and cleaned[1].isdigit():
        cleaned = cleaned[1:]
    if not _VERSION_RE.match(cleaned):
        raise ValueError(f"Invalid release version: {raw_version!r}")
    return cleaned


def normalize_repo(raw_repo: str) -> str:
    cleaned = raw_repo.strip().strip("/")
    if not _REPO_RE.match(cleaned):
        raise ValueError(f"Invalid GitHub repository slug (expected 'owner/repo'): {raw_repo!r}")
    return cleaned


def normalize_macos_symbol(raw_floor: str) -> str:
    cleaned = raw_floor.strip().lower()
    for prefix in (">=", "=="):
        if cleaned.startswith(prefix):
            cleaned = cleaned[len(prefix):].strip()
    cleaned = cleaned.strip("\"'").lstrip(":").strip()
    mapped = MACOS_VERSION_TO_SYMBOL.get(cleaned, cleaned)
    if not _SYMBOL_RE.match(mapped):
        raise ValueError(f"Invalid macOS version/codename for Homebrew Cask: {raw_floor!r}")
    return mapped


def _write_text_lf(path: Path, content: str) -> None:
    with path.open("w", encoding="utf-8", newline="\n") as fh:
        fh.write(content)


def _ruby_escape(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"')


def _find_platform_entry(
    platforms: dict[str, object],
    keys: tuple[str, ...],
) -> dict[str, object] | None:
    for key in keys:
        entry = platforms.get(key)
        if isinstance(entry, dict):
            return entry
    return None


def extract_macos_spec_from_latest_json(latest_json_path: Path) -> dict[str, str | None]:
    """Extract version, tag, repo, and macOS SHA-256 digests from a `latest.json` manifest."""
    if not latest_json_path.is_file():
        raise FileNotFoundError(f"latest.json not found: {latest_json_path}")

    data = json.loads(latest_json_path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"latest.json root must be a JSON object: {latest_json_path}")

    raw_version = str(data.get("version") or data.get("tag") or "").strip()
    if not raw_version:
        raise ValueError(f"latest.json is missing 'version': {latest_json_path}")
    version = normalize_version(raw_version)

    raw_tag = str(data.get("tag") or "").strip() or None
    platforms = data.get("platforms")
    if not isinstance(platforms, dict):
        raise ValueError(
            f"latest.json does not contain a multi-platform 'platforms' map with macOS entries: {latest_json_path}"
        )

    arm64_entry = _find_platform_entry(platforms, ARM64_MANIFEST_KEYS)
    x64_entry = _find_platform_entry(platforms, X64_MANIFEST_KEYS)

    arm64_sha: str | None = None
    x64_sha: str | None = None
    inferred_repo: str | None = None
    inferred_tag: str | None = raw_tag

    for label, entry in (("macos-arm64", arm64_entry), ("macos-x64", x64_entry)):
        if entry is None:
            continue
        url = str(entry.get("url") or "").strip()
        if url:
            clean_url = url.split("?", 1)[0].split("#", 1)[0].lower()
            if not (clean_url.endswith(".tar.gz") or clean_url.endswith(".tgz")):
                raise ValueError(
                    f"Expected .tar.gz URL for {label} in latest.json, got {url!r}"
                )
            m = _GH_DOWNLOAD_URL_RE.match(url)
            if m:
                if inferred_repo is None:
                    inferred_repo = m.group(1)
                if inferred_tag is None:
                    inferred_tag = m.group(2)

        raw_sha = str(entry.get("sha256") or "").strip()
        if not raw_sha:
            raise ValueError(f"latest.json entry for {label} is missing 'sha256'")
        norm_sha = normalize_sha256(raw_sha, field_name=f"{label} sha256")
        if label == "macos-arm64":
            arm64_sha = norm_sha
        else:
            x64_sha = norm_sha

    if arm64_sha is None and x64_sha is None:
        raise ValueError(
            f"No macOS artifact ('macos-aarch64' or 'macos-x86_64') found in {latest_json_path}"
        )

    return {
        "version": version,
        "tag": inferred_tag or version,
        "repo": inferred_repo,
        "arm64_sha256": arm64_sha,
        "x64_sha256": x64_sha,
    }


def build_zap_trash_paths(
    *,
    bundle_id: str = DEFAULT_BUNDLE_ID,
    app_name: str = DEFAULT_APP_NAME,
) -> list[str]:
    """Return accurate macOS cleanup paths sorted per Homebrew `Cask/ArrayAlphabetization`.

    Verified against:
      - `packages/desktop/src/platform/paths.rs` (`desktop_data_dir`, `desktop_cache_dir`,
        `crash_reports_dir`, `desktop_runtime_dir`)
      - `packages/gui-host/src/desktop-paths.ts` (`resolveDesktopHomeDir`, `resolveDesktopRuntimeDir`)
      - `packages/desktop/src/components/app_updater.rs` (`staging_root`)
    """
    paths = {
        "/tmp/pa-desktop-update",
        "/tmp/prime-agent-desktop-*",
        "~/.local/share/prime-agent-desktop",
        "~/Library/Application Support/prime-agent-desktop",
        "~/Library/Caches/prime-agent-desktop",
        f"~/Library/Logs/{app_name}",
        "~/Library/Logs/prime-agent-desktop",
        f"~/Library/Preferences/{bundle_id}.plist",
        f"~/Library/Saved Application State/{bundle_id}.savedState",
    }
    return sorted(paths, key=lambda p: (p.lower(), p))


def generate_cask_ruby(
    *,
    version: str,
    arm64_sha256: str | None = None,
    x64_sha256: str | None = None,
    repo: str = DEFAULT_RELEASE_REPO,
    tag: str | None = None,
    cask_token: str = DEFAULT_CASK_TOKEN,
    app_name: str = DEFAULT_APP_NAME,
    bundle_id: str = DEFAULT_BUNDLE_ID,
    desc: str = DEFAULT_DESC,
    homepage: str | None = None,
    macos_floor: str = DEFAULT_MACOS_SYMBOL,
    include_quarantine_postflight: bool = True,
    include_adhoc_caveats: bool = True,
) -> str:
    """Render a `brew style`-compliant Homebrew Cask Ruby definition (LF line endings)."""
    norm_ver = normalize_version(version)
    norm_repo = normalize_repo(repo)
    norm_macos = normalize_macos_symbol(macos_floor)

    norm_arm64 = normalize_sha256(arm64_sha256, field_name="arm64_sha256") if arm64_sha256 else None
    norm_x64 = normalize_sha256(x64_sha256, field_name="x64_sha256") if x64_sha256 else None
    if norm_arm64 is None and norm_x64 is None:
        raise ValueError("At least one of arm64_sha256 or x64_sha256 must be provided")

    resolved_tag = tag.strip() if isinstance(tag, str) and tag.strip() else norm_ver
    if resolved_tag == norm_ver:
        tag_expr = "#{version}"
    elif resolved_tag == f"v{norm_ver}":
        tag_expr = "v#{version}"
    else:
        tag_expr = _ruby_escape(resolved_tag)

    default_homepage = f"https://github.com/{norm_repo}"
    resolved_homepage = (homepage.strip() if homepage and homepage.strip() else default_homepage)
    needs_verified = not resolved_homepage.lower().startswith(default_homepage.lower())

    dual_arch = norm_arm64 is not None and norm_x64 is not None
    if dual_arch:
        arch_token = "#{arch}"
    elif norm_arm64 is not None:
        arch_token = "arm64"
    else:
        arch_token = "x64"

    asset_url = (
        f"https://github.com/{norm_repo}/releases/download/"
        f"{tag_expr}/prime-agent-desktop-#{{version}}-macos-{arch_token}.tar.gz"
    )
    if needs_verified:
        url_stanza = f'  url "{asset_url}",\n      verified: "github.com/{norm_repo}/"'
    else:
        url_stanza = f'  url "{asset_url}"'

    lines: list[str] = [f'cask "{_ruby_escape(cask_token)}" do']

    # Group 1: arch
    if dual_arch:
        lines.append('  arch arm: "arm64", intel: "x64"')
        lines.append("")

    # Group 2: version & sha256
    lines.append(f'  version "{_ruby_escape(norm_ver)}"')
    if dual_arch:
        lines.append(f'  sha256 arm:   "{norm_arm64}",')
        lines.append(f'         intel: "{norm_x64}"')
    else:
        only_sha = norm_arm64 or norm_x64
        lines.append(f'  sha256 "{only_sha}"')
    lines.append("")

    # Group 3: url, name, desc, homepage
    lines.append(url_stanza)
    lines.append(f'  name "{_ruby_escape(app_name)}"')
    lines.append(f'  desc "{_ruby_escape(desc.rstrip("."))}"')
    lines.append(f'  homepage "{_ruby_escape(resolved_homepage)}"')
    lines.append("")

    # Group 4: livecheck
    lines.extend([
        "  livecheck do",
        "    url :url",
        "    strategy :github_latest",
        "  end",
        "",
    ])

    # Group 5: auto_updates & depends_on
    lines.append("  auto_updates true")
    if not dual_arch:
        if norm_arm64 is not None:
            lines.append("  depends_on arch: :arm64")
        else:
            lines.append("  depends_on arch: :x86_64")
    lines.append(f"  depends_on macos: :{norm_macos}")
    lines.append("")

    # Group 6: artifacts (app)
    app_bundle = f"{_ruby_escape(app_name)}.app"
    lines.append(f'  app "prime-agent-desktop-#{{version}}-macos-{arch_token}/{app_bundle}"')
    lines.append("")

    # Group 7: postflight_steps (Homebrew 7+ declarative sandboxed install step DSL)
    if include_quarantine_postflight:
        lines.extend([
            "  postflight_steps do",
            '    run "/usr/bin/xattr",',
            f'        args:         ["-dr", "com.apple.quarantine", "{{{{appdir}}}}/{app_bundle}"],',
            "        must_succeed: false",
            "  end",
            "",
        ])

    # Group 8: uninstall
    lines.append(f'  uninstall quit: "{_ruby_escape(bundle_id)}"')
    lines.append("")

    # Group 9: zap
    lines.append("  zap trash: [")
    for trash_path in build_zap_trash_paths(bundle_id=bundle_id, app_name=app_name):
        lines.append(f'    "{_ruby_escape(trash_path)}",')
    lines.append("  ]")

    # Group 10: caveats
    if include_adhoc_caveats:
        lines.extend([
            "",
            "  caveats <<~EOS",
            f"    {app_name} is ad-hoc signed without Apple notarization.",
            "    If macOS Gatekeeper blocks first launch, run:",
            f'      xattr -dr com.apple.quarantine "/Applications/{app_bundle}"',
            "  EOS",
        ])

    lines.append("end")
    return "\n".join(lines) + "\n"


def render_tap_readme_snippet(
    *,
    tap_slug: str = DEFAULT_TAP_SLUG,
    cask_token: str = DEFAULT_CASK_TOKEN,
) -> str:
    cmd = f"brew install --cask {tap_slug.strip().strip('/')}/{cask_token.strip()}"
    return (
        "# homebrew-tap\n\n"
        "Homebrew tap for `nkanf-dev` tools.\n\n"
        "## Install\n\n"
        "```sh\n"
        "brew install nkanf-dev/tap/bthq\n"
        f"{cmd}\n"
        "```\n"
    )


def update_tap_readme_text(
    existing_text: str,
    *,
    tap_slug: str = DEFAULT_TAP_SLUG,
    cask_token: str = DEFAULT_CASK_TOKEN,
) -> str:
    """Idempotently add `brew install --cask <tap>/<cask>` to a tap README.md."""
    normalized = existing_text.replace("\r\n", "\n")
    install_cmd = f"brew install --cask {tap_slug.strip().strip('/')}/{cask_token.strip()}"
    if install_cmd in normalized:
        return normalized if normalized.endswith("\n") else normalized + "\n"

    if not normalized.strip():
        return render_tap_readme_snippet(tap_slug=tap_slug, cask_token=cask_token)

    sh_fence_re = re.compile(r"(```(?:sh|bash|zsh|shell)?\n)(.*?)(```)", re.DOTALL)
    match = sh_fence_re.search(normalized)
    if match:
        body = match.group(2)
        if body and not body.endswith("\n"):
            body += "\n"
        new_block = f"{match.group(1)}{body}{install_cmd}\n{match.group(3)}"
        updated = normalized[: match.start()] + new_block + normalized[match.end() :]
        return updated if updated.endswith("\n") else updated + "\n"

    trimmed = normalized.rstrip()
    return f"{trimmed}\n\n```sh\n{install_cmd}\n```\n"


def update_local_tap_dir(
    tap_dir: Path,
    cask_ruby: str,
    *,
    cask_token: str = DEFAULT_CASK_TOKEN,
    tap_slug: str = DEFAULT_TAP_SLUG,
    update_readme: bool = True,
) -> dict[str, Path]:
    """Write `Casks/<token>.rb` (and update `README.md`) inside a local tap checkout.

    Never runs `git commit` or `git push`.
    """
    if not tap_dir.is_dir():
        raise FileNotFoundError(f"Local tap directory does not exist: {tap_dir}")

    casks_dir = tap_dir / "Casks"
    casks_dir.mkdir(parents=True, exist_ok=True)
    cask_path = casks_dir / f"{cask_token}.rb"
    _write_text_lf(cask_path, cask_ruby)

    written: dict[str, Path] = {"cask": cask_path}
    if update_readme:
        readme_path = tap_dir / "README.md"
        existing = readme_path.read_text(encoding="utf-8") if readme_path.is_file() else ""
        updated_readme = update_tap_readme_text(
            existing,
            tap_slug=tap_slug,
            cask_token=cask_token,
        )
        _write_text_lf(readme_path, updated_readme)
        written["readme"] = readme_path

    return written


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(
        description="Generate Homebrew Tap Cask (Casks/prime-agent-desktop.rb) for Prime Agent Desktop."
    )
    p.add_argument("--latest-json", default=None, help="Read version, tag, and macOS sha256s from latest.json")
    p.add_argument("--version", default=None, help="Release version (e.g. 0.9.8-desktop-5 or 0.9.9)")
    p.add_argument("--tag", default=None, help="GitHub Release tag override (default: from latest.json or <version>)")
    p.add_argument("--arm64-sha256", default=None, help="SHA-256 of prime-agent-desktop-<ver>-macos-arm64.tar.gz")
    p.add_argument("--x64-sha256", default=None, help="Optional SHA-256 of prime-agent-desktop-<ver>-macos-x64.tar.gz")
    p.add_argument(
        "--repo",
        default=None,
        help=f"GitHub owner/repo hosting release assets (default: {DEFAULT_RELEASE_REPO})",
    )
    p.add_argument(
        "--bundle-id",
        default=DEFAULT_BUNDLE_ID,
        help=f"macOS CFBundleIdentifier for uninstall/zap stanzas (default: {DEFAULT_BUNDLE_ID})",
    )
    p.add_argument(
        "--macos-floor",
        default=DEFAULT_MACOS_SYMBOL,
        help=f"Minimum macOS version/codename for depends_on (default: {DEFAULT_MACOS_SYMBOL})",
    )
    p.add_argument("--desc", default=DEFAULT_DESC, help="Homebrew Cask description")
    p.add_argument("--homepage", default=None, help="Optional homepage URL override")
    p.add_argument("--out", default=None, help="Output file path for Casks/prime-agent-desktop.rb (or '-' for stdout)")
    p.add_argument(
        "--update-tap-dir",
        default=None,
        help="Optional local clone of nkanf-dev/homebrew-tap to write Casks/prime-agent-desktop.rb and README.md (no git push)",
    )
    p.add_argument(
        "--tap-slug",
        default=DEFAULT_TAP_SLUG,
        help=f"Tap slug used in README install snippet (default: {DEFAULT_TAP_SLUG})",
    )
    p.add_argument(
        "--no-update-readme",
        action="store_true",
        help="When --update-tap-dir is passed, do not modify README.md",
    )
    p.add_argument(
        "--emit-readme-snippet",
        action="store_true",
        help="Print the updated homebrew-tap README.md snippet",
    )
    args = p.parse_args(argv)

    manifest_spec: dict[str, str | None] = {}
    if args.latest_json:
        manifest_spec = extract_macos_spec_from_latest_json(Path(args.latest_json).resolve())

    version = args.version or manifest_spec.get("version")
    if not version:
        p.error("Pass --version or --latest-json <path>")

    tag = args.tag or manifest_spec.get("tag")
    repo = args.repo or manifest_spec.get("repo") or DEFAULT_RELEASE_REPO
    arm64_sha = args.arm64_sha256 or manifest_spec.get("arm64_sha256")
    x64_sha = args.x64_sha256 or manifest_spec.get("x64_sha256")
    if not arm64_sha and not x64_sha:
        p.error("Pass --arm64-sha256 (and/or --x64-sha256) or --latest-json containing macOS entries")

    cask_ruby = generate_cask_ruby(
        version=version,
        arm64_sha256=arm64_sha,
        x64_sha256=x64_sha,
        repo=repo,
        tag=tag,
        bundle_id=args.bundle_id,
        desc=args.desc,
        homepage=args.homepage,
        macos_floor=args.macos_floor,
    )

    wrote_file = False
    if args.out:
        if args.out.strip() == "-":
            sys.stdout.write(cask_ruby)
            wrote_file = True
        else:
            out_path = Path(args.out).resolve()
            out_path.parent.mkdir(parents=True, exist_ok=True)
            _write_text_lf(out_path, cask_ruby)
            print(f"[homebrew-cask] wrote {out_path}", file=sys.stderr)
            wrote_file = True

    if args.update_tap_dir:
        tap_dir = Path(args.update_tap_dir).resolve()
        written = update_local_tap_dir(
            tap_dir,
            cask_ruby,
            tap_slug=args.tap_slug,
            update_readme=not args.no_update_readme,
        )
        print(f"[homebrew-cask] updated local tap cask: {written['cask']} (no git commit/push run)", file=sys.stderr)
        if "readme" in written:
            print(f"[homebrew-cask] updated local tap README: {written['readme']}", file=sys.stderr)
        wrote_file = True

    if not wrote_file:
        sys.stdout.write(cask_ruby)

    if args.emit_readme_snippet:
        snippet = render_tap_readme_snippet(tap_slug=args.tap_slug)
        stream = sys.stdout if (args.out and args.out.strip() != "-") or args.update_tap_dir else sys.stderr
        stream.write(snippet)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
