# Prime Agent Desktop

**Version 0.9.8-desktop-3** | Native GPU desktop client for [Prime Agent](https://github.com/PrimeIntellect-ai/prime-agent)

Prime Agent Desktop is a native, GPU-rendered desktop client built on the official Prime Agent TypeScript monorepo. The interface is written in **Rust + GPUI**: no Electron, no Chromium process tree, and no WebView2 runtime. It communicates with the Prime Agent TypeScript daemon over a local Windows Named Pipe bridge, so sessions, subagents, Python cells, and kernel variables belong to a real Prime Agent daemon and persistent IPython kernels.

![Prime Agent Desktop workspace](docs/screenshots/01-main-workspace.png)

## Highlights

- **Self-healing rendering and poison-pill isolation**: a panic inside any single message block, card, or bridge event is caught and skipped on that frame (with automatic retry on the next frame), so one malformed block never crashes the whole window. Persistent poison-pill events are quarantined and logged rather than looping.
- **Diagnostics bundle export and one-click GitHub Issue reporting**: Settings > About now includes a **Diagnostics & Crash Reports** card. It exports a redacted `.zip` error bundle (structured `report.json`, `panic.log`, `bridge.log`, recent action breadcrumbs, system info) to the Desktop and reveals it in Explorer. **Report Issue on GitHub** opens a pre-filled issue page and also copies the full report to the clipboard. Global panic hooks now append full symbolized backtraces instead of overwriting logs.
- **Streaming performance and live Python output**: bridge pump coalesces token deltas with a 4 ms frame budget and stops forced 33 fps redraws when idle; Markdown rendering uses AST and streaming prefix caching (~10x faster streaming parses); path pills cache existence checks with zero disk IO on warm frames and skip unreachable UNC network paths; inline code variable lookup uses HashSet caching. Live Python `stdout` from `user_python_output` and tool progress now streams into the running code cell and auto-expands its output pane.
- **Workspace and layout stability**: conversation history renders a windowed tail (500 blocks by default, click **Load earlier history** to expand, Ctrl+F widens automatically); Inspect uses fixed-width tracks for type badges and previews to eliminate horizontal column jitter and suppresses floating-point tail-number repaint loops.

- **Native GPU rendering and custom chrome**: self-drawn title bar, bundled Maple Mono NF CN typography, custom SVG icon set, and dark / light theme palettes.
- **Agents as first-class citizens**: project-grouped topology sidebar for parent and spawned child agents, context menus, Spawn cards with task previews, and inline Agent Message cards with jump actions.
- **Subagent lifecycle and pane independence**: open child agents in the main pane or beside the current conversation. Each pane keeps its own input draft, attachments, expansion state, verbosity dropdown, and scroll position while sharing live transcript data when two panes view the same session.
- **Steer and Queue input**: send follow-up messages while an agent is working. Default **Steer** mode (`steer`) steers the active turn immediately; switch to **Queue** mode (`followUp`) with the composer badge, `Alt+S`, or `/steer` and `/queue`. Failed or rejected sends restore the draft instead of dropping input silently.
- **Clipboard image and file paste**: paste screenshots or images (`Ctrl+V`) as real PNG attachments and paste files copied from Explorer directly into the composer, with per-pane attachment chips.
- **IPython as the foundation**: rich Python cells with syntax highlighting, selectable text output, structured result previews, and `/py <code>` direct kernel execution that never touches the LLM context.
- **Inline variable inspection**: hover over variables in Python cells for live value tooltips, and click a variable name to focus it in the Inspect debugger panel.
- **Structured Python value visualization**: dictionaries, lists, tuples, and data structures render as collapsible Tree or Table components (`Rich` / `Text` toggle). Multiple `print` outputs are rendered as separate structured blocks interleaved with selectable plain text.
- **Code density preference**: by default tool cards stay compact with concise receipts (like the TUI). Toggle **Settings > Appearance > Expand code blocks by default** to open full Python code by default.
- **Debugger-grade Inspect panel**: watch and pin variables, double-click inline editing, safe delete confirmation, mini expression evaluation, and target session locking.
- **Tiling pane workspace**: independent split and tile panes (`pane_dock` controller) with linear-proportional splitter dragging, live drop-position preview, window-outside or `Esc` drop cancellation, and layout presets (`Alt+1` Focus, `Alt+2` Command, `Alt+3` Debug).
- **Agent topology graph and trace**: live graph nodes with Beside opening, multi-agent waterfall lane view, and trace tree with Markdown-clean previews.
- **Visual model selector and Provider configuration**: two-column provider and model picker with global search and capability badges. In **Settings > Model**, manage providers visually (`models.json`): add or edit `baseUrl`, `apiKey`, and API protocol, fetch remote models from the provider's `/models` endpoint, and select models to import into your configuration without hand-editing JSON.
- **Seamless auto-update and Settings > About**: background version check via `latest.json`, silent zip download with SHA-256 verification, non-modal banner below the title bar with **Restart & Update** and **Later**, plus an About settings tab with manual check and auto-update toggles.
- **Graph scale and Scope selector**: Workspace / All / Session scope switch, Sugiyama layered layout, PAVA coordinate assignment, quadtree culling, LOD clustering and batched canvas rendering.
- **Background tasks panel**: manage running subagents, abort bash, and control Cron and Heartbeat jobs from the Trace toolbar.
- **File path pills and Explorer integration**: left click opens the folder (or reveals a file with native Shell selection, no stray Explorer windows), right click copies absolute or relative paths.
- **Inspect reliability and detail context menu**: namespace listing via official attachment envelopes with base64/zlib chunking (no 64 KB stdout truncation), no blinking modified dots, Tree/Raw right-click menu (Copy Value, Copy Python repr, Copy JSON, Copy Path), selectable Raw text, and session-id alias routing.
- **Workspace isolation on session open**: opening an inactive session from another workspace preserves its original recorded working directory instead of moving it into the current workspace.
- **Full settings center and i18n**: real persistence to desktop `settings.json` and local preferences across 8 tabs (General, Appearance, Model, Agents, Daemons, Layout, Shortcuts, About), with English and Simplified Chinese UI switching.
- **Multi-daemon support**: discover and switch between Prime Agent daemons from Settings without terminating background daemons.

## Desktop environment isolation

Prime Agent Desktop uses its own dedicated runtime endpoints so it never interferes with your terminal-based Prime Agent sessions:

| Resource | Desktop value | Host CLI default (untouched) |
| --- | --- | --- |
| Daemon pipe | `\\.\pipe\prime-agent-desktop-daemon` | `\\.\pipe\prime-agent-daemon` |
| GUI bridge pipe | `\\.\pipe\prime-agent-gui-desktop` | N/A |
| Desktop `agentDir` | `~/.local/share/prime-agent-desktop/agent-home` | `~/.prime/agent` |
| Desktop `sessionDir` | `<agentDir>/sessions` | `~/.prime/agent/sessions` |
| Kernel virtualenv | `<prime-agent-desktop>/kernel-venv` | Global `kernel-venv` |

On first launch, the desktop bridge creates the isolated `agent-home` directory and seeds `settings.json`, `models.json`, and `auth.json` as initial configuration templates, without copying session transcripts from the host directory.

## Architecture

```
+-----------------------------+      Named Pipe       +---------------------+      +-------------------------+
| prime-agent-desktop.exe     |  <-- JSON-RPC/NDJSON ->| gui-host (Node.js)  |<---->| Prime Agent daemon(s)   |
| Rust + GPUI native client   |   pipe: gui-desktop   | session-daemon-hub  | pipe | + IPython kernel venvs   |
+-----------------------------+                       +---------------------+      +-------------------------+
```

- **`packages/desktop`**: Rust + GPUI native client crate (`prime-agent-desktop` binary).
  - `src/components/pane_dock/`: stateful tiling layout controller and splitter drag machine.
  - `src/components/rich_value/`: UTF-8-safe Python literal and JSON parser with Tree / Table views.
  - `src/components/pane_local_state.rs`: per-leaf UI state (dropdowns, verbosity, scroll) independent of session data.
  - `src/components/paste_attachments.rs`: clipboard image and file paste pipeline.
  - `src/i18n.rs` + `locales/`: embedded English and Simplified Chinese message catalogs.
- **`packages/gui-host`**: Node.js bridge translating GUI JSON-RPC commands to Prime Agent daemon connections (`daemon-bridge.ts`, `session-daemon-hub.ts`, `settings-store.ts`, `daemon-isolation.ts`).

## Building from source

Requirements:
- Rust nightly toolchain (pinned via `rust-toolchain.toml` or run with `rustup run nightly-2026-10-31`)
- Node.js 24+ and repository dependencies installed (`npm install`)
- Windows 10 / 11 x64 with DirectX 11 support

Build the GUI host bridge and release binary:

```powershell
node packages/gui-host/scripts/build.mjs
rustup run nightly-2026-10-31 cargo build --release --manifest-path packages/desktop/Cargo.toml --bin prime-agent-desktop
```

Build the portable release zip (bundles the executable, assets, fonts, `gui-host.mjs`, Node runtime packages, and Python runtime files):

```powershell
node packages/desktop/scripts/pack-portable.mjs
```

Output: `packages/desktop/release/prime-agent-desktop-0.9.8-desktop-3-win-x64.zip`.

## Running from the portable zip

1. Download `prime-agent-desktop-0.9.8-desktop-3-win-x64.zip` from GitHub Releases and extract it.
2. Run `start-prime-agent-desktop.cmd` (starts `prime-agent-gui-host` on `\\.\pipe\prime-agent-gui-desktop` and launches `prime-agent-desktop.exe`).
3. Keep `assets/`, `prime-agent-gui-host.mjs`, and `runtime/` next to the executable.

## Testing

Run the Rust unit and GPUI interaction test suite from `packages/desktop`:

```powershell
rustup run nightly-2026-10-31 cargo test --features test-support
```

Run the GUI host bridge tests from the repository root:

```powershell
npx tsx --test packages/gui-host/test/*.test.ts
```

## License

MIT License. Based on the official [Prime Agent](https://github.com/PrimeIntellect-ai/prime-agent) project.
