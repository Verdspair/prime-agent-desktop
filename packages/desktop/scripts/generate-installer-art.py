#!/usr/bin/env python3
"""Generate crisp 3x HiDPI 24-bit brand BMPs for the Windows NSIS installer.

Renders packages/desktop/assets/icon-macos.svg via headless Microsoft Edge/Chromium
into:
  - packages/desktop/scripts/installer-art/welcome-side.bmp (492x942, 3x of 164x314)
  - packages/desktop/scripts/installer-art/header-banner.bmp (450x171, 3x of 150x57)
"""

from __future__ import annotations

import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
from PIL import Image

SCRIPT_DIR = Path(__file__).resolve().parent
ASSETS_DIR = SCRIPT_DIR.parent / "assets"
ART_DIR = SCRIPT_DIR / "installer-art"
ICON_SVG = ASSETS_DIR / "icon-macos.svg"


def find_browser() -> Path:
    candidates = [
        Path(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        Path(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        Path(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
    ]
    for name in ("msedge", "msedge.exe", "chrome", "chrome.exe", "chromium"):
        hit = shutil.which(name)
        if hit:
            candidates.insert(0, Path(hit))
    for c in candidates:
        if c.is_file():
            return c
    raise FileNotFoundError("Could not find Microsoft Edge or Chrome for headless SVG rendering.")


def load_embedded_icon_svg() -> str:
    svg_text = ICON_SVG.read_text(encoding="utf-8")
    m = re.search(r"<svg\b[^>]*>.*</svg>", svg_text, re.DOTALL)
    if not m:
        raise ValueError(f"Could not extract <svg> element from {ICON_SVG}")
    svg = m.group(0)
    svg = re.sub(r'\bwidth="[^"]*"', 'width="100%"', svg, count=1)
    svg = re.sub(r'\bheight="[^"]*"', 'height="100%"', svg, count=1)
    return svg


def build_welcome_html(icon_svg: str) -> str:
    return f"""<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<style>
  * {{ margin: 0; padding: 0; box-sizing: border-box; }}
  html, body {{ width: 492px; height: 942px; overflow: hidden; background: #171439; }}
  .canvas {{
    position: relative;
    width: 492px;
    height: 942px;
    background:
      radial-gradient(420px 420px at 50% 42%, rgba(124, 58, 237, 0.34) 0%, rgba(79, 70, 229, 0.14) 45%, rgba(23, 20, 57, 0) 74%),
      radial-gradient(520px 440px at 85% 96%, rgba(109, 40, 217, 0.42) 0%, rgba(76, 29, 149, 0.12) 55%, rgba(23, 20, 57, 0) 80%),
      radial-gradient(360px 300px at 12% 8%, rgba(99, 102, 241, 0.18) 0%, rgba(23, 20, 57, 0) 70%),
      linear-gradient(165deg, #13112E 0%, #1E1B4B 44%, #2E2573 78%, #3B1D7A 100%);
    overflow: hidden;
  }}
  .rings {{
    position: absolute;
    left: 50%;
    top: 43%;
    transform: translate(-50%, -50%);
    width: 440px;
    height: 440px;
  }}
  .emblem-wrap {{
    position: absolute;
    left: 50%;
    top: 43%;
    transform: translate(-50%, -50%);
    width: 248px;
    height: 248px;
    filter: drop-shadow(0 24px 44px rgba(8, 6, 28, 0.55)) drop-shadow(0 6px 16px rgba(109, 40, 217, 0.35));
  }}
  .right-edge {{
    position: absolute;
    top: 0;
    right: 0;
    width: 2px;
    height: 100%;
    background: linear-gradient(180deg, rgba(255,255,255,0.06) 0%, rgba(196,181,253,0.16) 50%, rgba(255,255,255,0.06) 100%);
  }}
</style>
</head>
<body>
  <div class="canvas">
    <svg class="rings" viewBox="0 0 440 440" fill="none" xmlns="http://www.w3.org/2000/svg">
      <circle cx="220" cy="220" r="142" stroke="url(#rg1)" stroke-width="1.5" opacity="0.55"/>
      <circle cx="220" cy="220" r="186" stroke="url(#rg2)" stroke-width="1.2" opacity="0.32"/>
      <circle cx="220" cy="220" r="218" stroke="url(#rg2)" stroke-width="1" opacity="0.16"/>
      <defs>
        <linearGradient id="rg1" x1="80" y1="80" x2="360" y2="360" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stop-color="#C4B5FD" stop-opacity="0.7"/>
          <stop offset="50%" stop-color="#818CF8" stop-opacity="0.25"/>
          <stop offset="100%" stop-color="#A78BFA" stop-opacity="0.6"/>
        </linearGradient>
        <linearGradient id="rg2" x1="40" y1="40" x2="400" y2="400" gradientUnits="userSpaceOnUse">
          <stop offset="0%" stop-color="#E0E7FF" stop-opacity="0.5"/>
          <stop offset="100%" stop-color="#7C3AED" stop-opacity="0.15"/>
        </linearGradient>
      </defs>
    </svg>
    <div class="emblem-wrap">{icon_svg}</div>
    <div class="right-edge"></div>
  </div>
</body>
</html>
"""


def build_header_html(icon_svg: str) -> str:
    return f"""<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<style>
  * {{ margin: 0; padding: 0; box-sizing: border-box; }}
  html, body {{ width: 450px; height: 171px; overflow: hidden; background: #FFFFFF; }}
  .bar {{
    width: 450px;
    height: 171px;
    background: #FFFFFF;
    display: flex;
    align-items: center;
    justify-content: flex-end;
    padding-right: 34px;
  }}
  .icon-box {{
    width: 124px;
    height: 124px;
    filter: drop-shadow(0 6px 14px rgba(30, 27, 75, 0.16));
  }}
</style>
</head>
<body>
  <div class="bar"><div class="icon-box">{icon_svg}</div></div>
</body>
</html>
"""


def render_bmp(browser: Path, html: str, w: int, h: int, out_bmp: Path, work: Path) -> None:
    html_file = work / f"{out_bmp.stem}.html"
    png_file = work / f"{out_bmp.stem}.png"
    profile_dir = work / f"profile-{out_bmp.stem}"
    html_file.write_text(html, encoding="utf-8")
    subprocess.run(
        [
            str(browser),
            "--headless=new",
            "--disable-gpu",
            "--hide-scrollbars",
            "--force-device-scale-factor=1",
            f"--window-size={w},{h + 120}",
            f"--user-data-dir={profile_dir}",
            f"--screenshot={png_file}",
            html_file.as_uri(),
        ],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    im = Image.open(png_file).convert("RGB").crop((0, 0, w, h))
    out_bmp.parent.mkdir(parents=True, exist_ok=True)
    im.save(out_bmp, format="BMP")
    print(f"[installer-art] wrote {out_bmp} ({w}x{h}, {out_bmp.stat().st_size} bytes)")


def main() -> None:
    browser = find_browser()
    icon_svg = load_embedded_icon_svg()
    with tempfile.TemporaryDirectory(prefix="pa-installer-art-") as tmp:
        work = Path(tmp)
        render_bmp(browser, build_welcome_html(icon_svg), 492, 942, ART_DIR / "welcome-side.bmp", work)
        render_bmp(browser, build_header_html(icon_svg), 450, 171, ART_DIR / "header-banner.bmp", work)


if __name__ == "__main__":
    main()
