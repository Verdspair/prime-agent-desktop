#!/usr/bin/env python3
"""Unit tests for `pack_cross.py` and `generate_homebrew_cask.py`."""

from __future__ import annotations

import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import generate_homebrew_cask as cask_gen  # noqa: E402
import pack_cross  # noqa: E402

ARM64_SHA = "a" * 64
X64_SHA = "b" * 64


class PackCrossAndHomebrewCaskTests(unittest.TestCase):
    def _make_fake_project(self, root: Path, *, with_icns: bool = True) -> tuple[Path, Path, Path]:
        repo_root = root / "repo"
        project_dir = repo_root / "packages" / "desktop"
        assets_dir = project_dir / "assets"
        (assets_dir / "themes").mkdir(parents=True)
        (assets_dir / "themes" / "theme-cool.json").write_text('{"name":"cool"}\n', encoding="utf-8")
        # Should be filtered out by SKIP_ASSETS:
        (assets_dir / "gui_prefs.json").write_text('{"private":true}\n', encoding="utf-8")
        (assets_dir / "icon-raw.png").write_bytes(b"\x89PNG\r\n\x1a\nfakepng")
        if with_icns:
            (assets_dir / "AppIcon.icns").write_bytes(b"icns\x00\x00\x00\x10fakeicns")

        (project_dir / "package.json").write_text(
            json.dumps({"name": "prime-agent-desktop", "version": "0.9.8-desktop-5"}),
            encoding="utf-8",
        )

        bin_dir = project_dir / "target" / "release"
        bin_dir.mkdir(parents=True)
        unix_bin = bin_dir / "prime-agent-desktop"
        unix_bin.write_bytes(b"\xcf\xfa\xed\xfeFAKE_MACHO_BINARY")
        win_bin = bin_dir / "prime-agent-desktop.exe"
        win_bin.write_bytes(b"MZFAKE_PE_BINARY")
        return repo_root, project_dir, bin_dir

    def test_make_plist_defaults_and_xml_validity(self) -> None:
        xml_text = pack_cross.make_plist("0.9.8-desktop-5", icon_name="AppIcon")
        parsed = plistlib.loads(xml_text.encode("utf-8"))

        self.assertEqual(parsed["CFBundleInfoDictionaryVersion"], "6.0")
        self.assertEqual(parsed["CFBundleName"], "Prime Agent Desktop")
        self.assertEqual(parsed["CFBundleDisplayName"], "Prime Agent Desktop")
        self.assertEqual(parsed["CFBundleIdentifier"], "dev.nkanf.prime-agent-desktop")
        self.assertEqual(parsed["CFBundleExecutable"], "prime-agent-desktop")
        self.assertEqual(parsed["CFBundleIconFile"], "AppIcon")
        self.assertEqual(parsed["CFBundlePackageType"], "APPL")
        self.assertEqual(parsed["CFBundleShortVersionString"], "0.9.8-desktop-5")
        self.assertEqual(parsed["CFBundleVersion"], "0.9.8-desktop-5")
        self.assertEqual(parsed["LSApplicationCategoryType"], "public.app-category.developer-tools")
        self.assertEqual(parsed["LSMinimumSystemVersion"], "13.0")
        self.assertEqual(parsed["NSPrincipalClass"], "NSApplication")
        self.assertIs(parsed["NSHighResolutionCapable"], True)
        self.assertIs(parsed["NSSupportsAutomaticGraphicsSwitching"], True)

    def test_make_plist_without_icon_and_xml_escaping(self) -> None:
        xml_text = pack_cross.make_plist(
            "0.9.9-rc1",
            executable_name="pa-bin",
            icon_name=None,
            bundle_id="dev.nkanf.custom-id",
            display_name="Prime & Agent <Desktop>",
            min_system_version="14.0",
        )
        parsed = plistlib.loads(xml_text.encode("utf-8"))
        self.assertNotIn("CFBundleIconFile", parsed)
        self.assertEqual(parsed["CFBundleIdentifier"], "dev.nkanf.custom-id")
        self.assertEqual(parsed["CFBundleDisplayName"], "Prime & Agent <Desktop>")
        self.assertEqual(parsed["LSMinimumSystemVersion"], "14.0")

    def test_pack_macos_app_bundle_layout_and_permissions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo_root, project_dir, bin_dir = self._make_fake_project(root, with_icns=True)
            out_dir = root / "dist"

            rc = pack_cross.main([
                "--platform", "macos",
                "--arch", "arm64",
                "--version", "0.9.8-desktop-5",
                "--project-dir", str(project_dir),
                "--repo-root", str(repo_root),
                "--binary", str(bin_dir / "prime-agent-desktop"),
                "--out-dir", str(out_dir),
                "--bundle-app",
                "--no-adhoc-sign",
                "--skip-runtime",
            ])
            self.assertEqual(rc, 0)

            tar_path = out_dir / "prime-agent-desktop-0.9.8-desktop-5-macos-arm64.tar.gz"
            self.assertTrue(tar_path.is_file())

            prefix = "prime-agent-desktop-0.9.8-desktop-5-macos-arm64/Prime Agent Desktop.app"
            with tarfile.open(tar_path, "r:gz") as tf:
                members = {m.name: m for m in tf.getmembers()}
                exe_key = f"{prefix}/Contents/MacOS/prime-agent-desktop"
                plist_key = f"{prefix}/Contents/Info.plist"
                icon_key = f"{prefix}/Contents/Resources/AppIcon.icns"
                theme_key = f"{prefix}/Contents/Resources/assets/themes/theme-cool.json"
                prefs_key = f"{prefix}/Contents/Resources/assets/gui_prefs.json"
                manifest_key = f"{prefix}/Contents/Resources/bundle-manifest.json"

                self.assertIn(exe_key, members)
                self.assertEqual(members[exe_key].mode, 0o755)
                self.assertIn(plist_key, members)
                self.assertIn(icon_key, members)
                self.assertIn(theme_key, members)
                self.assertNotIn(prefs_key, members)
                self.assertIn(manifest_key, members)

                plist_bytes = tf.extractfile(members[plist_key]).read()  # type: ignore[union-attr]
                plist_data = plistlib.loads(plist_bytes)
                self.assertEqual(plist_data["CFBundleIdentifier"], "dev.nkanf.prime-agent-desktop")
                self.assertEqual(plist_data["CFBundleIconFile"], "AppIcon")

                bundle_manifest = json.loads(
                    tf.extractfile(members[manifest_key]).read().decode("utf-8")  # type: ignore[union-attr]
                )
                self.assertEqual(bundle_manifest["target"], "macos-aarch64")
                self.assertEqual(bundle_manifest["layout"], "macos-app")
                self.assertEqual(bundle_manifest["binary"], "Contents/MacOS/prime-agent-desktop")

    def test_adhoc_sign_modes_and_signing_order(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            app_dir = Path(tmp) / "Prime Agent Desktop.app"
            app_dir.mkdir()

            # Auto mode on non-macOS skips cleanly
            with mock.patch.object(pack_cross.sys, "platform", "win32"):
                self.assertFalse(pack_cross.adhoc_sign_app_bundle(app_dir, adhoc_sign=None))
                self.assertFalse(pack_cross.adhoc_sign_app_bundle(app_dir, adhoc_sign=False))
                with self.assertRaises(RuntimeError):
                    pack_cross.adhoc_sign_app_bundle(app_dir, adhoc_sign=True)

            # Verify pack_macos signs AFTER bundle-manifest.json is finalized on disk
            repo_root, project_dir, bin_dir = self._make_fake_project(Path(tmp) / "w")
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            calls: list[list[str]] = []

            def fake_run(cmd: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                target_app = Path(cmd[-1])
                self.assertTrue((target_app / "Contents" / "Resources" / "bundle-manifest.json").is_file())
                calls.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            with (
                mock.patch.object(pack_cross.sys, "platform", "darwin"),
                mock.patch.object(pack_cross.shutil, "which", return_value="/usr/bin/codesign"),
                mock.patch.object(pack_cross.subprocess, "run", side_effect=fake_run),
            ):
                pack_cross.pack_macos(
                    project_dir,
                    repo_root,
                    bin_dir / "prime-agent-desktop",
                    "0.9.8-desktop-5",
                    "arm64",
                    out_dir,
                    True,
                    with_runtime=False,
                    runtime_dir=None,
                    icns_path=None,
                    packaged_at="2026-12-30T00:00:00Z",
                    adhoc_sign=True,
                )

            self.assertEqual(len(calls), 2)
            self.assertEqual(calls[0][:5], ["/usr/bin/codesign", "--force", "--deep", "--sign", "-"])
            self.assertEqual(calls[1][:4], ["/usr/bin/codesign", "--verify", "--deep", "--strict"])

    def test_dmg_validation_and_mocked_hdiutil(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo_root, project_dir, bin_dir = self._make_fake_project(root)
            out_dir = root / "out"
            out_dir.mkdir()

            # --dmg without --bundle-app is rejected
            with self.assertRaises(ValueError):
                pack_cross.pack_macos(
                    project_dir,
                    repo_root,
                    bin_dir / "prime-agent-desktop",
                    "0.9.8-desktop-5",
                    "arm64",
                    out_dir,
                    False,
                    with_runtime=False,
                    runtime_dir=None,
                    icns_path=None,
                    packaged_at="2026-12-30T00:00:00Z",
                    adhoc_sign=False,
                    build_dmg=True,
                )

            # --dmg on non-macOS raises clear RuntimeError
            with mock.patch.object(pack_cross.sys, "platform", "win32"):
                with self.assertRaises(RuntimeError):
                    pack_cross.pack_macos(
                        project_dir,
                        repo_root,
                        bin_dir / "prime-agent-desktop",
                        "0.9.8-desktop-5",
                        "arm64",
                        out_dir,
                        True,
                        with_runtime=False,
                        runtime_dir=None,
                        icns_path=None,
                        packaged_at="2026-12-30T00:00:00Z",
                        adhoc_sign=False,
                        build_dmg=True,
                    )

            # Mocked macOS hdiutil builds .dmg while primary return value stays .tar.gz
            def fake_hdiutil(cmd: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                src_idx = cmd.index("-srcfolder") + 1
                src_folder = Path(cmd[src_idx])
                self.assertTrue((src_folder / "Prime Agent Desktop.app").is_dir())
                dmg_out = Path(cmd[-1])
                dmg_out.write_bytes(b"FAKE_UDZO_DMG")
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            with (
                mock.patch.object(pack_cross.sys, "platform", "darwin"),
                mock.patch.object(pack_cross.shutil, "which", return_value="/usr/bin/hdiutil"),
                mock.patch.object(pack_cross.Path, "symlink_to", autospec=True),
                mock.patch.object(pack_cross.subprocess, "run", side_effect=fake_hdiutil),
            ):
                primary = pack_cross.pack_macos(
                    project_dir,
                    repo_root,
                    bin_dir / "prime-agent-desktop",
                    "0.9.8-desktop-5",
                    "arm64",
                    out_dir,
                    True,
                    with_runtime=False,
                    runtime_dir=None,
                    icns_path=None,
                    packaged_at="2026-12-30T00:00:00Z",
                    adhoc_sign=False,
                    build_dmg=True,
                )

            self.assertEqual(primary.name, "prime-agent-desktop-0.9.8-desktop-5-macos-arm64.tar.gz")
            self.assertTrue((out_dir / "prime-agent-desktop-0.9.8-desktop-5-macos-arm64.dmg").is_file())

    def test_windows_and_macos_manifest_merging_without_linux_and_cask_e2e(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo_root, project_dir, bin_dir = self._make_fake_project(root)
            out_dir = root / "dist"
            latest_json = out_dir / "latest.json"

            # 1. Package Windows x64
            self.assertEqual(
                pack_cross.main([
                    "--platform", "windows",
                    "--arch", "x64",
                    "--version", "0.9.8-desktop-5",
                    "--project-dir", str(project_dir),
                    "--repo-root", str(repo_root),
                    "--binary", str(bin_dir / "prime-agent-desktop.exe"),
                    "--out-dir", str(out_dir),
                    "--skip-runtime",
                    "--emit-manifest", str(latest_json),
                    "--notes", "Windows + macOS release",
                ]),
                0,
            )

            # 2. Package macOS arm64 (no Linux!)
            self.assertEqual(
                pack_cross.main([
                    "--platform", "macos",
                    "--arch", "arm64",
                    "--version", "0.9.8-desktop-5",
                    "--project-dir", str(project_dir),
                    "--repo-root", str(repo_root),
                    "--binary", str(bin_dir / "prime-agent-desktop"),
                    "--out-dir", str(out_dir),
                    "--bundle-app",
                    "--no-adhoc-sign",
                    "--skip-runtime",
                    "--emit-manifest", str(latest_json),
                ]),
                0,
            )

            manifest = json.loads(latest_json.read_text(encoding="utf-8"))
            win_zip = out_dir / "prime-agent-desktop-0.9.8-desktop-5-win-x64.zip"
            mac_tar = out_dir / "prime-agent-desktop-0.9.8-desktop-5-macos-arm64.tar.gz"
            expected_win_sha = hashlib.sha256(win_zip.read_bytes()).hexdigest()
            expected_mac_sha = hashlib.sha256(mac_tar.read_bytes()).hexdigest()

            self.assertEqual(manifest["version"], "0.9.8-desktop-5")
            self.assertEqual(manifest["tag"], "0.9.8-desktop-5")
            self.assertEqual(manifest["notes"], "Windows + macOS release")
            # Top-level url/sha256 preserved for legacy Windows x64 auto-updater
            self.assertEqual(manifest["sha256"], expected_win_sha)
            self.assertTrue(manifest["url"].endswith("/0.9.8-desktop-5/prime-agent-desktop-0.9.8-desktop-5-win-x64.zip"))

            platforms = manifest["platforms"]
            self.assertEqual(set(platforms.keys()), {"windows-x86_64", "macos-aarch64"})
            self.assertNotIn("linux-x86_64", platforms)
            self.assertNotIn("linux-aarch64", platforms)
            self.assertEqual(platforms["macos-aarch64"]["sha256"], expected_mac_sha)
            self.assertEqual(platforms["macos-aarch64"]["format"], "tar.gz")

            # Verify Windows zip internal layout
            with zipfile.ZipFile(win_zip) as zf:
                self.assertIn(
                    "prime-agent-desktop-0.9.8-desktop-5-win-x64/prime-agent-desktop.exe",
                    zf.namelist(),
                )

            # 3. End-to-end: generate arm64-only Homebrew Cask directly from latest.json
            cask_out = out_dir / "Casks" / "prime-agent-desktop.rb"
            self.assertEqual(
                cask_gen.main(["--latest-json", str(latest_json), "--out", str(cask_out)]),
                0,
            )
            raw_bytes = cask_out.read_bytes()
            self.assertNotIn(b"\r\n", raw_bytes)
            cask_text = raw_bytes.decode("utf-8")
            self.assertIn('version "0.9.8-desktop-5"', cask_text)
            self.assertIn(f'sha256 "{expected_mac_sha}"', cask_text)
            self.assertIn("depends_on arch: :arm64", cask_text)
            self.assertIn("depends_on macos: :ventura", cask_text)
            self.assertNotIn('arch arm: "arm64", intel: "x64"', cask_text)
            self.assertIn(
                'url "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/#{version}/prime-agent-desktop-#{version}-macos-arm64.tar.gz"',
                cask_text,
            )
            self.assertIn(
                'app "prime-agent-desktop-#{version}-macos-arm64/Prime Agent Desktop.app"',
                cask_text,
            )

            # 4. Now merge macOS x64 into latest.json and verify dual-arch Cask generation
            self.assertEqual(
                pack_cross.main([
                    "--platform", "macos",
                    "--arch", "x64",
                    "--version", "0.9.8-desktop-5",
                    "--project-dir", str(project_dir),
                    "--repo-root", str(repo_root),
                    "--binary", str(bin_dir / "prime-agent-desktop"),
                    "--out-dir", str(out_dir),
                    "--bundle-app",
                    "--no-adhoc-sign",
                    "--skip-runtime",
                    "--emit-manifest", str(latest_json),
                ]),
                0,
            )
            mac_x64_tar = out_dir / "prime-agent-desktop-0.9.8-desktop-5-macos-x64.tar.gz"
            expected_x64_sha = hashlib.sha256(mac_x64_tar.read_bytes()).hexdigest()

            cask_dual_out = out_dir / "Casks" / "prime-agent-desktop-dual.rb"
            self.assertEqual(
                cask_gen.main(["--latest-json", str(latest_json), "--out", str(cask_dual_out)]),
                0,
            )
            dual_text = cask_dual_out.read_text(encoding="utf-8")
            self.assertIn('arch arm: "arm64", intel: "x64"', dual_text)
            self.assertIn(f'sha256 arm:   "{expected_mac_sha}",', dual_text)
            self.assertIn(f'       intel: "{expected_x64_sha}"', dual_text)
            self.assertNotIn("depends_on arch:", dual_text)
            self.assertIn(
                'url "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/#{version}/prime-agent-desktop-#{version}-macos-#{arch}.tar.gz"',
                dual_text,
            )
            self.assertIn(
                'app "prime-agent-desktop-#{version}-macos-#{arch}/Prime Agent Desktop.app"',
                dual_text,
            )

    def test_pack_linux_remains_intact(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo_root, project_dir, bin_dir = self._make_fake_project(root)
            out_dir = root / "linux-out"

            self.assertEqual(
                pack_cross.main([
                    "--platform", "linux",
                    "--arch", "x64",
                    "--version", "0.9.8-desktop-5",
                    "--project-dir", str(project_dir),
                    "--repo-root", str(repo_root),
                    "--binary", str(bin_dir / "prime-agent-desktop"),
                    "--out-dir", str(out_dir),
                    "--format", "appdir",
                    "--skip-runtime",
                ]),
                0,
            )
            self.assertTrue(
                (out_dir / "prime-agent-desktop-0.9.8-desktop-5-linux-x64-AppDir.tar.gz").is_file()
            )

    def test_cask_tag_variants_homepage_verified_and_zap_paths(self) -> None:
        # `v`-prefixed tag + custom non-GitHub homepage adds `verified:`
        ruby = cask_gen.generate_cask_ruby(
            version="v0.9.9",
            tag="v0.9.9",
            arm64_sha256=ARM64_SHA.upper(),
            x64_sha256=X64_SHA,
            homepage="https://primeagent.example",
            macos_floor=">= :ventura",
        )
        self.assertIn('version "0.9.9"', ruby)
        self.assertIn(f'sha256 arm:   "{ARM64_SHA}",', ruby)
        self.assertIn('/releases/download/v#{version}/prime-agent-desktop-#{version}-macos-#{arch}.tar.gz"', ruby)
        self.assertIn('verified: "github.com/nkanf-dev/prime-agent-desktop/"', ruby)
        self.assertIn("depends_on macos: :ventura", ruby)
        self.assertIn('uninstall quit: "dev.nkanf.prime-agent-desktop"', ruby)

        # Verify source-verified zap paths
        zap_paths = cask_gen.build_zap_trash_paths()
        for expected in (
            "/tmp/pa-desktop-update",
            "/tmp/prime-agent-desktop-*",
            "~/.local/share/prime-agent-desktop",
            "~/Library/Application Support/prime-agent-desktop",
            "~/Library/Caches/prime-agent-desktop",
            "~/Library/Logs/Prime Agent Desktop",
            "~/Library/Logs/prime-agent-desktop",
            "~/Library/Preferences/dev.nkanf.prime-agent-desktop.plist",
            "~/Library/Saved Application State/dev.nkanf.prime-agent-desktop.savedState",
        ):
            self.assertIn(expected, zap_paths)
        self.assertEqual(zap_paths, sorted(zap_paths, key=lambda p: (p.lower(), p)))

    def test_cask_validation_errors(self) -> None:
        with self.assertRaises(ValueError):
            cask_gen.generate_cask_ruby(version="0.9.9", arm64_sha256="not-hex")

        with self.assertRaises(ValueError):
            cask_gen.generate_cask_ruby(version="0.9.9")

        with tempfile.TemporaryDirectory() as tmp:
            win_only_manifest = Path(tmp) / "latest.json"
            win_only_manifest.write_text(
                json.dumps({
                    "version": "0.9.8-desktop-4",
                    "url": "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-4/prime-agent-desktop-0.9.8-desktop-4-win-x64.zip",
                    "sha256": ARM64_SHA,
                    "platforms": {
                        "windows-x86_64": {
                            "url": "https://github.com/nkanf-dev/prime-agent-desktop/releases/download/0.9.8-desktop-4/prime-agent-desktop-0.9.8-desktop-4-win-x64.zip",
                            "sha256": ARM64_SHA,
                            "format": "zip",
                        }
                    },
                }),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                cask_gen.extract_macos_spec_from_latest_json(win_only_manifest)

    def test_update_local_tap_dir_and_idempotent_readme(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tap_dir = Path(tmp) / "homebrew-tap"
            (tap_dir / "Formula").mkdir(parents=True)
            readme = tap_dir / "README.md"
            readme.write_text(
                "# homebrew-tap\n\n"
                "Homebrew tap for `nkanf-dev` tools.\n\n"
                "## Install\n\n"
                "```sh\n"
                "brew install nkanf-dev/tap/bthq\n"
                "```\n",
                encoding="utf-8",
            )

            for _ in range(2):
                buf = io.StringIO()
                with mock.patch.object(sys, "stderr", buf):
                    rc = cask_gen.main([
                        "--version", "0.9.8-desktop-5",
                        "--arm64-sha256", ARM64_SHA,
                        "--update-tap-dir", str(tap_dir),
                    ])
                self.assertEqual(rc, 0)

            cask_file = tap_dir / "Casks" / "prime-agent-desktop.rb"
            self.assertTrue(cask_file.is_file())
            self.assertNotIn(b"\r\n", cask_file.read_bytes())

            readme_bytes = readme.read_bytes()
            self.assertNotIn(b"\r\n", readme_bytes)
            readme_text = readme_bytes.decode("utf-8")
            self.assertIn("brew install nkanf-dev/tap/bthq", readme_text)
            self.assertEqual(
                readme_text.count("brew install --cask nkanf-dev/tap/prime-agent-desktop"),
                1,
            )


if __name__ == "__main__":
    unittest.main()
