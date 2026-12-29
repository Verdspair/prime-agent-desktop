# Prime Agent Desktop Development & Hot Reload

## Naming
The local development crate is `prime-agent-desktop` (lib `pa_desktop`, binary `prime-agent-desktop`), no longer `pa-gui-proto`. `main.rs` sets `#![windows_subsystem = "windows"]` so double-clicking the binary never spawns a black Windows Terminal console.

## GPUI Hot Reload Reality
`gpui` 0.3 / `gpui-kit` 1.1.0 builds native Rust element trees. Unlike React/TS, there is no built-in in-process JS-style HMR for arbitrary Rust structs holding `Entity` handles. Two practical fast paths are used instead:

1. **Rust UI incremental rebuild + auto-relaunch (`scripts/dev_watch.py`)**
   - Run `python scripts/dev_watch.py` (or add `--fast-link` to cut PDB debuginfo size for faster linking).
   - Watches `src/`, `locales/`, `assets/layouts/` and debounces saves by 400 ms.
   - Compiles incrementally, kills ONLY the dev GUI PID it spawned (never kills `python.exe` or unrelated `node.exe`), and launches a fresh window.
   - Bridge state and chat history live in the persistent desktop daemon (`\.\pipe\prime-agent-desktop-daemon`), so restarting the GUI window reloads the existing session and transcript automatically without losing context.
   - Build errors do NOT close the currently open window.

2. **TS bridge (`gui-host`) hot reload without Rust recompile**
   - `gui-host` runs as a separate Node process speaking JSON-RPC over `\.\pipe\prime-agent-gui-desktop`.
   - After editing `packages/gui-host/src/*.ts`, run `npm run build` in `packages/gui-host`, then restart only the bridge node child (or close and reopen the dev GUI window, which spawns the updated `dist/gui-host.mjs` immediately — 0s Rust compile time).
