# Prime Agent Desktop

**Version 0.9.9** | Native GPU desktop client for [Prime Agent](https://github.com/PrimeIntellect-ai/prime-agent)

Prime Agent Desktop is a native, GPU-rendered desktop client built on top of the official Prime Agent TypeScript monorepo (version-aligned with Prime Agent `0.9.9`). The interface is written in **Rust + GPUI**: no Electron, no Chromium process tree, and no WebView2 runtime. It talks to the official Prime Agent TypeScript runtime over a local Windows Named Pipe bridge, so your sessions, subagents, model tools, and Python variables belong to the real Prime Agent daemon and its persistent IPython kernel.

---

## Overview & Features

### Native GPU window and custom chrome

- **Rust + GPUI rendering**: rendered directly through GPUI on the GPU, with no DOM layout pass and no browser runtime dependency.
- **Native window chrome**: self-drawn title bar with minimize, maximize / restore, and close buttons. Dragging the blank title-bar area moves the window, and maximize / restore redraws immediately with no white flash or unpainted border.
- **Typography**: bundled **Maple Mono NF CN** (Regular, SemiBold, Bold, Italic) is the default font, with full Nerd Font glyph coverage for file, branch, tool, and agent icons.

### Agents as first-class citizens

Prime Agent spawns child agents through `rlm.spawn(...)`. Prime Agent Desktop treats that family tree as primary navigation rather than burying subagents inside tool output:

- **Project-grouped sidebar with topology tree**: the sidebar groups sessions by project and renders parent, child, and sibling spawn relationships as a live tree. Virtualized rendering keeps the tree responsive with 1000+ sessions and deeply nested hierarchies.
- **Precise context menu**: right-clicking a tree row opens its context menu exactly at the mouse position, with automatic edge flipping near window boundaries.
- **Configurable click behavior**: single-click behavior is configurable in Settings. The default replaces the main conversation pane binding. You can switch it to **Focus only** (reveal the agent without rebinding the main pane) or **New split** (open it in a new pane). Holding `Ctrl` or `Shift` temporarily overrides the configured default per click.
- **Flow-preserving cards**:
  - **Agent Message cards**: clicking the card body expands or collapses the full message in place, keeping scroll position and conversation flow. Only the dedicated jump button rebinds the current pane to that agent.
  - **Spawn cards**: clicking a Spawn card directly focuses the spawned child agent's live session so you can watch or continue its work immediately.

### IPython as the foundation and `/py` direct execution

Prime Agent runs its tools, skills, and subagent orchestration in a persistent IPython kernel. Prime Agent Desktop exposes that kernel directly:

- **Rich Python cells**: syntax-highlighted code cells with streaming stdout / stderr, expression results, formatted tracebacks, and diffs.
- **Python `/py` direct kernel execution**: `/py <code>` sends code straight to the current agent's real, persistent IPython namespace through `AgentSession.runUserPython` (`execute_python` / `user_python_exec`). It never goes through an LLM prompt, never triggers a model turn, and never pollutes model context. Your variables, imports, helper functions, and `rlm` identity are the exact ones the agent itself uses.

### Debugger-grade Inspect panel

The **Inspect** panel is a live debugger for the target agent's Python namespace:

- **Pin / Watch pinning**: pin or watch important variables at the top of the panel so they stay visible as the namespace changes.
- **Double-click inline edit**: double-click a variable value to edit it inline; the edit runs as a Python assignment in the target kernel.
- **Delete confirmation**: deleting a variable requires a second confirmation step before it is removed from kernel state.
- **Mini Eval**: a bottom input bar evaluates expressions silently (`silent = true`) to inspect types, shapes, slices, or helper state without emitting chat cells.
- **Target Agent Lock**: locking the Inspect target keeps it bound to the chosen agent even when keyboard focus or the main conversation pane moves to another agent.
- **Rich previews**: pandas DataFrames render as scrollable table grids, PNG / image values render inline, and rich objects render an HTML preview.
- **Dirty change markers**: variables whose values changed since the last refresh are highlighted with a **Dirty** indicator so kernel mutations stand out immediately.

### Chat inline image gallery and Lightbox modal

The TUI can only print an `[image]` placeholder for image output. Prime Agent Desktop renders images inline:

- **Compact gallery**: multiple images in a message or tool result sit side by side in a compact gallery labeled with their file names.
- **Lightbox modal**: clicking an image opens a centered modal viewer.
  - Mouse wheel zooms centered on the cursor position.
  - Click-and-drag pans around large images.
  - Double-click toggles between **1:1 native size** and **Fit to viewport**.
  - A bottom toolbar provides zoom in / out, 1:1, fit, and reset controls, alongside keyboard shortcuts (`+` / `=` zoom in, `-` zoom out, `0` fit, `1` 1:1, `Escape` close).

### Tiling Pane UX and presets

Three layout presets reorganize the workspace around your current task:

| Preset | Shortcut | Layout intent |
| --- | --- | --- |
| **Focus** | `Alt+1` | Primary conversation plus trace ledger for deep reading |
| **Command** | `Alt+2` | Multi-agent supervision: parent, child sessions, and topology graph side by side |
| **Debug** | `Alt+3` | Conversation plus Python Inspect and kernel tooling |

- **Conversation slots vs tool slots**: conversation slots rebind to whichever agent you select. Tool slots use tabs (**Inspect / Trace / Graph**) so debugger and topology views keep their state and do not disappear when you switch agents.
- **Pane lock and zoom**: lock a pane to pin its target agent or tool binding, and zoom a pane to temporarily maximize its leaf without losing the surrounding layout.

### Themes

Themes are loaded from external JSON files (`assets/themes/*.json`) so colors can be edited or extended without recompiling:

- **Default**: `Neutral Graphite`.
- **Bundled alternatives**: `Warm Slate` and `Cool Abyss`.
- **Optional artistic themes**: `Trans Aurora` and `Trans Kawaii`. These themes support background gradients, diagonal ribbon bands, soft aurora glow shapes, translucent cards, and blue-pink gradient accent bars.

Use `Ctrl+Shift+T` to cycle loaded themes or `Ctrl+,` to open Settings.

---

## Architecture

Prime Agent Desktop keeps the official TypeScript runtime and Python kernel authoritative. The Rust client never reimplements agent state machines; it renders state and sends commands through the bridge:

```text
+---------------------------+        Windows Named Pipe         +------------------------------+
|  GPUI native client       |     NDJSON JSON-RPC 2.0 framing    |  TS `prime-agent-gui-host`   |
|  (Rust + gpui-kit)        | <-------------------------------> |  (packages/gui-host)         |
|  - Sidebar & tree         |   requests / responses / events   |  - GUI protocol & routing    |
|  - Tiling panes & cards   |                                   |  - Event fan-out to sockets  |
|  - Inspect & Lightbox     |                                   |                              |
+---------------------------+                                   +--------------+---------------+
                                                                               |
                                                                               | `DaemonClient` /
                                                                               | `DaemonAgentConnection`
                                                                               v
+---------------------------+     NDJSON over daemon socket     +------------------------------+
|  Persistent IPython       | <-------------------------------> |  Prime Agent Daemon          |
|  kernel of target Agent   |     session events & results      |  (official 0.9.9 runtime)    |
|  - namespace & variables  |                                   |  - sessions, subagents, auth |
|  - `runUserPython` exec   |                                   |  - compaction, resume        |
+---------------------------+                                   +--------------+---------------+
                                                                               |
                                                                               | kernel RPC
                                                                               v
                                                              (target Agent's IPython kernel)
```

- **NDJSON JSON-RPC over Windows Named Pipe**: the GPUI client and `prime-agent-gui-host` exchange newline-delimited JSON-RPC requests, responses, and streaming notifications.
- **Official daemon bindings**: `gui-host` connects through Prime Agent's `DaemonClient` and `DaemonAgentConnection`, receiving streamed messages, tool calls, subagent lifecycle events, and image attachments.
- **Direct kernel path**: `/py` and Inspect evaluations run through the daemon's user-Python execution path on the target session's existing IPython kernel, sharing namespace and `rlm` context without starting an LLM turn.

---

## Data isolation

Prime Agent Desktop is designed to run **alongside** your existing Prime Agent CLI / TUI sessions without hijacking or shutting them down:

- **Dedicated daemon endpoint**: Desktop connects to its own daemon socket `\\.\pipe\prime-agent-desktop-daemon` rather than attaching to the default CLI daemon pipe.
- **Dedicated GUI bridge pipe**: the release launcher binds `prime-agent-gui-host` and the Rust client to `\\.\pipe\prime-agent-gui-desktop`.
- **Dedicated Python kernel environment**: Desktop points `PRIME_AGENT_KERNEL_PYTHON` at its own isolated kernel venv interpreter (with `prime-agent-runtime` and `dill` installed), separate from the CLI's managed `kernel-venv`.

Because daemon pipe, bridge pipe, and kernel Python are all distinct, launching or closing Prime Agent Desktop does not kill, restart, or evict sessions running in the Prime Agent CLI or TUI. Global settings and saved transcripts still live under `~/.prime/agent/` unless configured otherwise.

---

## Installation & Usage

### System requirements

- **OS**: Windows 10 (1809+) or Windows 11, x64, with a DirectX 11 capable GPU and current graphics drivers.
- **Runtime prerequisites**: the release bundle includes the prebuilt Rust binary, bundled `gui-host` bridge script, `assets/` (fonts, themes, layouts, icon, slash-command metadata), and the launcher scripts. You still need:
  - **Node.js 24** (or compatible Node 22+ runtime; Node 24 recommended) on `PATH` to run `prime-agent-gui-host`.
  - A Python environment with `prime-agent-runtime` and `dill` for the Desktop kernel (or an existing Prime Agent `0.9.9` checkout to provision it).

### Quick start from the release zip

1. Download `prime-agent-desktop-0.9.9-win-x64.zip` from GitHub Releases.
2. Extract it to a folder such as `C:\Tools\prime-agent-desktop`. Keep `assets/`, `prime-agent-gui-host.mjs`, and the `.cmd` scripts together in that folder.
3. Double-click **`start-prime-agent-desktop.cmd`**.

The launcher starts `prime-agent-gui-host` on `\\.\pipe\prime-agent-gui-desktop` (starting or attaching to the Desktop daemon on `\\.\pipe\prime-agent-desktop-daemon` with the isolated kernel Python), then launches `prime-agent-desktop.exe` with the bundle folder as the working directory so relative `assets/fonts` and `assets/themes` paths resolve correctly.

> If you move or pin a shortcut to the bundle, set **Start in** to the extracted bundle root. Fonts, themes, and `interaction_prefs` / `gui_prefs.json` are resolved relative to the working directory.

### Configuration reference

| Setting / environment variable | Purpose |
| --- | --- |
| `PRIME_AGENT_KERNEL_PYTHON` | Path to the `python.exe` of the dedicated Desktop kernel venv (must have `prime-agent-runtime` and `dill`). |
| `PA_GUI_PIPE` | Overrides the GUI bridge Named Pipe. Desktop default: `\\.\pipe\prime-agent-gui-desktop`. |
| Desktop daemon socket | `\\.\pipe\prime-agent-desktop-daemon` (kept separate from the CLI daemon socket). |
| `PA_DAEMON_CLI_ENTRY` / `PA_CLI_ENTRY` | Optional explicit path to Prime Agent `cli.js` used by the bridge. |
| `PA_GUI_REQUEST_TIMEOUT_MS` | Bridge request timeout in milliseconds (default `60000`). |

---

## Building from Source

### Toolchain requirements and why they are pinned

- **Node 24** and `npm` with **npm workspaces**: the TypeScript side is built inside the official Prime Agent monorepo. Workspace packages (`@earendil-works/pi-coding-agent`, `@earendil-works/pi-agent-core`, and `prime-agent-gui-host`) resolve each other through workspace links, and `esbuild` bundles the bridge from workspace sources.
- **Rust `nightly-2026-10-31`** (with `rust-src`): GPUI and `gpui-kit` depend on unstable Rust features and exact crate/toolchain expectations (including Cargo metadata and std internals). Building on stable Rust or an unpinned newer nightly fails or produces subtle layout/rendering breakages, so the release pins `nightly-2026-10-31`.
- **Visual Studio 2022 Build Tools** with the **Desktop development with C++** workload (MSVC linker and Windows SDK), including `rc.exe` so `winresource` can embed `assets/icon.ico` and file version metadata into the `.exe`.

### Steps

1. Check out the official Prime Agent monorepo at version `0.9.9` (branch / tag matching Desktop `0.9.9`, which includes the `user_python_exec` / `runUserPython` daemon support and the `prime-agent-gui-host` package under `packages/gui-host`).

2. Install workspace dependencies and build the TypeScript packages with Node 24:

```powershell
npm install
npm run build --workspace=packages/coding-agent
npm run build --workspace=packages/gui-host
```

3. Install the pinned Rust toolchain:

```powershell
rustup toolchain install nightly-2026-10-31 --component rust-src
```

4. Build the native Rust client and assemble the portable release bundle from `packages/desktop`:

```powershell
cd packages/desktop
npm run build
node scripts/pack-portable.mjs
```

The portable archive `prime-agent-desktop-0.9.9-win-x64.zip` is written with `prime-agent-desktop.exe`, `assets/`, the self-contained `prime-agent-gui-host.mjs` bridge, and the bundled TypeScript `runtime/` and `node_modules/` payload. All bridge imports use relative paths, so the extracted folder works from any directory.

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Alt+1` / `Alt+2` / `Alt+3` | Apply **Focus** / **Command** / **Debug** layout preset |
| `Alt+/` | Toggle the left agent sidebar |
| `Alt+D` / `Alt+Shift+D` | Split current pane right / down |
| `Ctrl+W` | Close focused pane view (session stays alive) |
| `Ctrl+Alt+Z` | Restore current layout preset panes |
| `Ctrl+,` | Open or close Settings (themes, fonts, click behavior) |
| `Ctrl+Shift+T` | Cycle loaded JSON themes |
| `Ctrl` / `Shift` (hold while clicking sidebar row) | Temporarily override configured click behavior (new split / focus override) |
| Double-click variable in Inspect | Edit the variable value inline |
| `+` or `=` (Lightbox) | Zoom in |
| `-` (Lightbox) | Zoom out |
| `0` (Lightbox) | Fit image to viewport |
| `1` or double-click (Lightbox) | Toggle 1:1 native size vs fit |
| `Escape` | Close the active modal or image Lightbox |

Mouse actions: use the lock toggle on a tool pane header to pin its Inspect target, and use the zoom button on a pane header to maximize or restore it within the window.

---

## Built-in Slash Commands

| Command | Usage | Description |
| --- | --- | --- |
| `/py` | `/py <code>` | Execute Python directly in the current agent's persistent IPython kernel. No LLM prompt and no model context mutation. |
| `/layout` | `/layout [focus\|command\|debug]` | Switch tiling layout preset. |
| `/agent` | `/agent [name]` | Focus or open a specific agent in a conversation slot. |
| `/model` | `/model [search]` | Open the model selector or filter models. |
| `/effort` | `/effort [level]` | Set the thinking / reasoning effort level. |
| `/fast` | `/fast` | Toggle OpenAI Fast mode. |
| `/tier` | `/tier [default\|flex\|priority\|auto]` | Show or set model service tier. |
| `/settings` | `/settings` | Open the Settings modal. |

Standard Prime Agent session commands exposed by the connected daemon (such as `/compact`, `/clear`, and `/fork`, where supported by the bridge) follow official Prime Agent behavior. Slash command metadata is loaded from `assets/slash_commands.json`.

---

## Known Limitations & Roadmap

### Known limitations in 0.9.9

- **Windows x64 only**: this release packages Windows x64 with Windows Named Pipes. macOS and Linux builds are not included.
- **Bridge launch via launcher script**: `start-prime-agent-desktop.cmd` is required for the default experience because it coordinates bridge and Desktop daemon startup, pipes, and `PRIME_AGENT_KERNEL_PYTHON`. Starting the bridge automatically inside the Rust process is still on the roadmap.
- **Kernel environment setup**: direct `/py` and Inspect mutation require a kernel interpreter with `prime-agent-runtime` and `dill` provided through `PRIME_AGENT_KERNEL_PYTHON`.
- **Shared global settings directory**: auth, model catalog, and saved transcripts under `~/.prime/agent/` are shared with the official installation; runtime isolation comes from separate daemon and bridge pipes.

### Roadmap

- Auto-spawn and lifecycle supervision of `prime-agent-gui-host` and its isolated daemon directly from the Rust process, with pipe discovery handshakes.
- Signed Windows installer (MSI or Inno Setup) in addition to the portable zip.
- Notebook-style `/py` input history (`Up` / `Down`) and pinning evaluated cells into chat.
- One-click review and apply of kernel `edit` diffs, plus per-child `git` worktree isolation controls.
- Cross-platform GPUI packages for macOS and Linux with Unix domain socket transport.
- Workspace trust policies and per-agent tool sandbox controls in the UI.

---

## License

MIT License. Upstream Prime Agent is Copyright (c) 2025 Mario Zechner and Copyright (c) 2026 Prime Intellect, licensed under the MIT License. Third-party fonts (Maple Mono NF CN) and bundled icon assets remain under their respective licenses.
