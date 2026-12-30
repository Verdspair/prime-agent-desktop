# Prime Agent Desktop

A native GPU-rendered desktop client for [Prime Agent](https://github.com/PrimeIntellect-ai/prime-agent), built with **Rust + GPUI** and a lightweight TypeScript Named Pipe bridge.

No Electron, no Chromium process tree, and no WebView2 — sessions, subagents, Python cells, and live kernel variables run directly against a real Prime Agent daemon and persistent IPython kernels.

![Prime Agent Desktop workspace](docs/screenshots/01-main-workspace.png)

## Key Features

- **Native GPU UI (`packages/desktop`)**: Written in Rust with GPUI (`gpui` / `gpui-kit`), featuring custom window chrome, bundled Maple Mono NF CN fonts, dark/light themes, and self-healing frame isolation so a malformed block never crashes the window.
- **Multi-Agent & Multi-Pane Workspace**: Project-grouped session sidebar, agent topology canvas, session tree modal, split/zoom/drag-docking panes with per-pane input drafts, attachments, scroll position, and verbosity controls (`Overview` / `Details` / `All`).
- **Steer & Queue Prompting**: Send follow-up instructions while an agent is running — steer the active turn immediately (`Alt+S` / `/steer`) or queue follow-up turns (`/queue`), with composer history (`Up` / `Down`) and clipboard image/file paste (`Ctrl+V`).
- **IPython-First Experience**: Syntax-highlighted Python cells with live streaming `stdout`, direct `/py <code>` execution outside LLM context, inline variable tooltips, and collapsible Tree/Table rendering for structured Python values (`RichValue`).
- **Debugger-Grade Inspect & Trace Panels**: Watch, pin, filter, and inline-edit live kernel variables; inspect activity waterfall, background tasks, heartbeats, and execution traces.
- **Isolated Desktop Bridge (`packages/gui-host`)**: Connects the Rust client to an isolated desktop daemon (`~/.local/share/prime-agent-desktop`) over Windows Named Pipes without interfering with terminal CLI sessions.
- **Built-in Updater & Diagnostics**: Seamless in-app update checks against GitHub Releases, plus one-click redacted diagnostics `.zip` export and pre-filled GitHub Issue reporting under **Settings > About**.

## Installation

Download the latest release from [**Releases**](https://github.com/nkanf-dev/prime-agent-desktop/releases/latest):

### Windows (x64)
- **Installer (Recommended)**: `prime-agent-desktop-<version>-win-x64-setup.exe` — installs to `%LOCALAPPDATA%\Programs\Prime Agent Desktop` with Start Menu / Desktop shortcuts and automatic updates.
- **Portable**: `prime-agent-desktop-<version>-win-x64.zip` — extract anywhere and launch `prime-agent-desktop.exe`.

### macOS (Apple Silicon, macOS 13+)
- **Homebrew Cask (Recommended)**:
  ```bash
  brew install --cask nkanf-dev/tap/prime-agent-desktop
  ```
- **Disk Image / Archive**: `prime-agent-desktop-<version>-macos-arm64.dmg` (drag to `/Applications`) or `prime-agent-desktop-<version>-macos-arm64.tar.gz` (also used by the built-in auto-updater).
  > Because the app is ad-hoc signed without Apple notarization, if Gatekeeper blocks first launch run: `xattr -dr com.apple.quarantine "/Applications/Prime Agent Desktop.app"`.

## Repository Layout

| Path | Description |
| --- | --- |
| `packages/desktop` | Native Rust + GPUI desktop application (`prime-agent-desktop`) |
| `packages/gui-host` | TypeScript Named Pipe JSON-RPC bridge and daemon hub |
| `packages/coding-agent`, `packages/agent`, `packages/ai`, `packages/tui` | Core Prime Agent runtime & daemon packages (based on v0.9.8) |
| `prime-agent-runtime` | Persistent Python IPython / RLM kernel runtime |

## Development

### Prerequisites

- **Rust** nightly toolchain (`rustup toolchain install nightly-2026-10-31`)
- **Node.js** 22+ and `npm`
- **Python** 3.11+ (for dev watch / test runner scripts)

### Build & Run

```bash
# 1. Build the TypeScript gui-host bridge
cd packages/gui-host
npm run typecheck
npm run build

# 2. Check & run the native Rust desktop client
cd ../desktop
rustup run nightly-2026-10-31 cargo check --lib --bins
python scripts/dev_watch.py --once
```

### Testing

```bash
# gui-host unit tests
cd packages/gui-host
node --import tsx --test test/*.test.ts

# Desktop isolated Rust test suite (555+ tests)
cd ../desktop
python scripts/run_all_tests.py --workers 8
```

### Packaging Portable Release (Windows)

```bash
cd packages/desktop
rustup run nightly-2026-10-31 cargo build --release --bin prime-agent-desktop
node scripts/pack-portable.mjs
```

## Issues & Feedback

Bug reports and feature requests are welcome in [**GitHub Issues**](https://github.com/nkanf-dev/prime-agent-desktop/issues). When reporting a bug or crash, please attach the redacted diagnostics archive from **Settings > About > Diagnostics**.

## Credits & License

Built on top of [Prime Agent](https://github.com/PrimeIntellect-ai/prime-agent) (v0.9.8). See [LICENSE](LICENSE) for license details.
