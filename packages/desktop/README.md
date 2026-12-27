# Prime Agent Desktop

Native GPUI desktop client for Prime Agent, built with Rust and the `gpui-kit` 1.1.0 component stack.

## Prerequisites

- Rust toolchain `nightly-2026-10-31` installed via `rustup`. GPUI requires this exact nightly toolchain. Verify it with `rustup run nightly-2026-10-31 rustc --version`.
- A Windows MSVC C++ build environment (Visual Studio Build Tools with the Desktop development with C++ workload and Windows SDK) so `winresource` and native crates can link.
- Node.js and npm from the repository root. Run `npm install` at the monorepo root so `gui-host` and bundling tools (`esbuild` or `tsgo`) are available.

## Build

From the monorepo root:

```sh
npm run build -w packages/desktop
```

Or from `packages/desktop` directly:

```powershell
powershell -ExecutionPolicy Bypass -File ./scripts/build-release.ps1
```

Useful options:

- `-SkipBuild`: Package an already-built `target/release/prime-agent-desktop.exe` without recompiling.
- `-NoZip`: Skip creating the release `.zip` archive under `target/dist`.

The script compiles `prime-agent-desktop.exe` with `rustup run nightly-2026-10-31 cargo build --release --bin prime-agent-desktop`, stages `assets/` (excluding local `gui_prefs.json`) and the bundled TypeScript `gui-host` bridge into `target/release-bundle/`, and writes launchers plus `bundle-manifest.json`.

## Run tests

From `packages/desktop`:

```sh
npm test
```

This runs `rustup run nightly-2026-10-31 cargo test --features test-support --lib`.

## Connect to the `gui-host` bridge

The desktop client talks to Prime Agent through a local Windows Named Pipe carrying newline-delimited JSON (NDJSON) JSON-RPC messages. It does not run an agent loop inside the UI process.

- Default pipe path: `\\.\pipe\prime-agent-gui` (`DEFAULT_PIPE_NAME` in `src/bridge_client.rs`).
- Pipe server: `packages/gui-host` (`prime-agent-gui-host` workspace package), which hosts the Prime Agent coding-agent sessions and exposes RPCs plus event notifications over the pipe.
- Standalone from the monorepo: run `npm run start -w packages/gui-host` (uses `tsx src/main.ts`) in one terminal, then launch `packages/desktop/target/release/prime-agent-desktop.exe` in another.
- Release bundle launchers: `target/release-bundle/start-prime-agent-desktop.cmd` (or the generated `.ps1`) starts `prime-agent-gui-host.mjs` alongside the desktop executable and passes the pipe name to both processes.

`BridgeClient::connect` retries until the pipe server is listening, keeps a dedicated writer mutex for UI requests, and runs a background reader thread that dispatches responses by request `id` and pushes server `event` notifications to the UI thread.

## Syncing prototype sources

`Cargo.toml`, `package.json`, and `scripts/` are owned by this package. When syncing newer Rust sources from an external prototype, copy `src/` and `assets/` without overwriting `Cargo.toml`.
