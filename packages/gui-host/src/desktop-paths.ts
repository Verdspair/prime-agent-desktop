import { chmodSync, existsSync, lstatSync, mkdirSync, realpathSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, posix as posixPath, resolve, win32 as win32Path } from "node:path";
import { getAgentDir, getSessionDirEnvOverride } from "../../coding-agent/src/config.js";

export const WINDOWS_DESKTOP_BRIDGE_PIPE = "\\\\.\\pipe\\prime-agent-gui-desktop";
export const WINDOWS_DESKTOP_DAEMON_PIPE = "\\\\.\\pipe\\prime-agent-desktop-daemon";

const SHARED_SYSTEM_TEMP_DIRS = new Set(["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"]);

function pathFor(platform: NodeJS.Platform): typeof win32Path | typeof posixPath {
	return platform === "win32" ? win32Path : posixPath;
}

function resolveForPlatform(raw: string, platform: NodeJS.Platform): string {
	const p = pathFor(platform);
	const trimmed = raw.trim();
	if (!trimmed) return "";
	if (platform === process.platform || p.isAbsolute(trimmed)) {
		return p.resolve(trimmed);
	}
	return p.normalize(trimmed);
}

export function getCurrentUid(): number {
	return typeof process.getuid === "function" ? process.getuid() : 0;
}

/**
 * Resolve the canonical persistent home directory for Prime Agent Desktop (`PA_DESKTOP_HOME`).
 * - win32: `PA_DESKTOP_HOME` or `%USERPROFILE%\.local\share\prime-agent-desktop`
 * - linux: `PA_DESKTOP_HOME` or `${XDG_DATA_HOME:-$HOME/.local/share}/prime-agent-desktop`
 * - darwin: `PA_DESKTOP_HOME` or `~/Library/Application Support/prime-agent-desktop`
 *   (falling back to `~/.local/share/prime-agent-desktop` if that directory already exists
 *   and `Application Support/prime-agent-desktop` does not).
 */
export function resolveDesktopHomeDir(
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	homeDir?: string,
	existsFn: (p: string) => boolean = existsSync,
): string {
	const p = pathFor(platform);
	const explicit = env.PA_DESKTOP_HOME?.trim();
	if (explicit) {
		return resolveForPlatform(explicit, platform);
	}
	const resolvedHome = homeDir !== undefined
		? homeDir
		: platform === "win32"
			? (env.USERPROFILE?.trim() || homedir())
			: (env.HOME?.trim() || homedir());

	if (platform === "win32") {
		return p.join(resolvedHome, ".local", "share", "prime-agent-desktop");
	}
	if (platform === "darwin") {
		const appSupport = p.join(resolvedHome, "Library", "Application Support", "prime-agent-desktop");
		const legacy = p.join(resolvedHome, ".local", "share", "prime-agent-desktop");
		if (!existsFn(appSupport) && existsFn(legacy)) {
			return legacy;
		}
		return appSupport;
	}
	const xdgData = env.XDG_DATA_HOME?.trim();
	if (xdgData && p.isAbsolute(xdgData)) {
		return p.join(xdgData, "prime-agent-desktop");
	}
	return p.join(resolvedHome, ".local", "share", "prime-agent-desktop");
}

/**
 * Resolve the canonical private runtime socket directory (`PA_DESKTOP_RUNTIME_DIR`).
 * - win32: `""` (Named Pipe namespace)
 * - linux: `PA_DESKTOP_RUNTIME_DIR` or `${XDG_RUNTIME_DIR}/prime-agent-desktop` (if absolute)
 *   else `/tmp/prime-agent-desktop-${uid}`
 * - darwin: `PA_DESKTOP_RUNTIME_DIR` or `/tmp/prime-agent-desktop-${uid}`
 */
export function resolveDesktopRuntimeDir(
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	uid: number = getCurrentUid(),
): string {
	if (platform === "win32") return "";
	const explicit = env.PA_DESKTOP_RUNTIME_DIR?.trim();
	if (explicit) {
		return resolveForPlatform(explicit, platform);
	}
	if (platform === "linux") {
		const xdgRuntime = env.XDG_RUNTIME_DIR?.trim();
		if (xdgRuntime && posixPath.isAbsolute(xdgRuntime)) {
			return posixPath.join(xdgRuntime, "prime-agent-desktop");
		}
	}
	return `/tmp/prime-agent-desktop-${uid}`;
}

/** Default bridge IPC endpoint (`gui-host` <-> Rust desktop / Python `prime-gui`). */
export function resolveDesktopBridgeEndpoint(
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	uid: number = getCurrentUid(),
): string {
	if (platform === "win32") {
		return WINDOWS_DESKTOP_BRIDGE_PIPE;
	}
	return posixPath.join(resolveDesktopRuntimeDir(platform, env, uid), "gui.sock");
}

/** Default isolated desktop daemon socket (always outside `coding-agent`'s `defaultDaemonSocketDir()`). */
export function resolveDesktopDaemonSocket(
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	uid: number = getCurrentUid(),
): string {
	if (platform === "win32") {
		return WINDOWS_DESKTOP_DAEMON_PIPE;
	}
	return posixPath.join(resolveDesktopRuntimeDir(platform, env, uid), "daemon.sock");
}

/**
 * Expand a bare IPC endpoint name into a full platform endpoint path:
 * - win32: `foo` -> `\\.\pipe\foo`
 * - POSIX: `foo` -> `<runtimeDir>/foo.sock` (or `<runtimeDir>/foo` if ending in `.sock`)
 */
export function normalizeEndpointName(
	raw: string,
	platform: NodeJS.Platform = process.platform,
	runtimeDir?: string,
	env: NodeJS.ProcessEnv = process.env,
	uid: number = getCurrentUid(),
): string {
	const trimmed = raw.trim();
	if (!trimmed) return "";
	if (platform === "win32") {
		if (!trimmed.startsWith("\\\\.\\pipe\\") && !trimmed.includes("/") && !trimmed.includes("\\")) {
			return `\\\\.\\pipe\\${trimmed}`;
		}
		return trimmed;
	}
	if (!trimmed.includes("/") && !trimmed.includes("\\")) {
		const dir = runtimeDir !== undefined && runtimeDir.trim()
			? resolveForPlatform(runtimeDir, platform)
			: resolveDesktopRuntimeDir(platform, env, uid);
		const fileName = trimmed.endsWith(".sock") ? trimmed : `${trimmed}.sock`;
		return posixPath.join(dir, fileName);
	}
	return trimmed;
}

/**
 * Normalize a daemon/bridge socket path for identity comparison:
 * - win32: normalize slashes to `\` and lowercase (case-insensitive Named Pipes)
 * - darwin/linux: preserve exact case and POSIX `/` separators (canonicalizing parent symlinks natively)
 */
export function normalizeSocketKey(
	socketPath: string,
	platform: NodeJS.Platform = process.platform,
): string {
	const trimmed = socketPath.trim();
	if (!trimmed) return "";
	if (platform === "win32") {
		return trimmed.replace(/\//g, "\\").toLowerCase();
	}
	const resolved = posixPath.isAbsolute(trimmed)
		? posixPath.resolve(trimmed)
		: platform === process.platform
			? resolve(trimmed)
			: posixPath.normalize(trimmed);
	if (platform === process.platform) {
		try {
			const dir = posixPath.dirname(resolved);
			const base = posixPath.basename(resolved);
			const realDir = realpathSync.native ? realpathSync.native(dir) : realpathSync(dir);
			return posixPath.join(realDir, base);
		} catch {
			return resolved;
		}
	}
	return resolved;
}

/**
 * True if `socketPath` identifies an isolated Prime Agent Desktop daemon socket:
 * matches either the resolved platform desktop daemon socket OR `"prime-agent-desktop"` substring.
 */
export function isDesktopDaemonSocket(
	socketPath: string | undefined,
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	uid: number = getCurrentUid(),
): boolean {
	if (typeof socketPath !== "string" || !socketPath.trim()) return false;
	const trimmed = socketPath.trim();
	if (trimmed.toLowerCase().includes("prime-agent-desktop")) {
		return true;
	}
	const desktopDefault = resolveDesktopDaemonSocket(platform, env, uid);
	return normalizeSocketKey(trimmed, platform) === normalizeSocketKey(desktopDefault, platform);
}

/** Maximum UTF-8 byte length for POSIX `sockaddr_un.sun_path` (excluding NUL terminator). */
export function getMaxUnixSocketPathBytes(platform: NodeJS.Platform = process.platform): number {
	if (platform === "win32") return Number.POSITIVE_INFINITY;
	return platform === "darwin" ? 103 : 107;
}

/** Throw a descriptive error if a POSIX Unix domain socket path exceeds OS `sun_path` byte limits. */
export function validateUnixSocketPathLength(
	socketPath: string,
	platform: NodeJS.Platform = process.platform,
): void {
	if (platform === "win32") return;
	const maxBytes = getMaxUnixSocketPathBytes(platform);
	const byteLength = Buffer.byteLength(socketPath, "utf8");
	if (byteLength > maxBytes) {
		throw new Error(
			`Unix socket path exceeds ${platform} sun_path limit (${byteLength} > ${maxBytes} UTF-8 bytes): ${socketPath}`,
		);
	}
}

/**
 * Ensure a POSIX Unix domain socket's parent directory exists with `0o700` permissions
 * and is owned by the current user (when `process.getuid` is available).
 */
export function ensurePrivateSocketDir(
	socketPath: string,
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	uid: number = getCurrentUid(),
): void {
	if (platform === "win32") return;
	const dir = dirname(socketPath);
	const existed = existsSync(dir);
	if (!existed) {
		mkdirSync(dir, { recursive: true, mode: 0o700 });
	}
	if (SHARED_SYSTEM_TEMP_DIRS.has(dir)) {
		const st = statSync(dir);
		if (!st.isDirectory()) {
			throw new Error(`Socket parent path is not a directory: ${dir}`);
		}
		return;
	}
	const st = lstatSync(dir);
	if (!st.isDirectory()) {
		throw new Error(`Socket directory exists and is not a directory: ${dir}`);
	}
	if (typeof process.getuid === "function" && st.uid !== process.getuid()) {
		throw new Error(`Socket directory is not owned by the current user: ${dir}`);
	}
	const runtimeDir = resolveDesktopRuntimeDir(platform, env, uid);
	const isDedicatedRuntimeDir = normalizeSocketKey(dir, platform) === normalizeSocketKey(runtimeDir, platform);
	if (!existed || isDedicatedRuntimeDir) {
		chmodSync(dir, 0o700);
	}
}

export function resolveDesktopPrefsPath(
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	homeDir?: string,
	existsFn: (p: string) => boolean = existsSync,
): string {
	const explicit = env.PA_DESKTOP_PREFS_PATH?.trim();
	if (explicit) {
		return resolveForPlatform(explicit, platform);
	}
	const p = pathFor(platform);
	return p.join(resolveDesktopHomeDir(platform, env, homeDir, existsFn), "gui-desktop-prefs.json");
}

/**
 * Locate the bundled/monorepo `coding-agent` CLI entrypoint across portable, macOS `.app`,
 * Linux AppDir, and development workspace layouts.
 */
export function resolveBundledCliEntry(
	here: string,
	env: NodeJS.ProcessEnv = process.env,
	existsFn: (p: string) => boolean = existsSync,
	platform: NodeJS.Platform = process.platform,
): string | undefined {
	const p = pathFor(platform);
	const candidates = [
		env.PA_CLI_ENTRY?.trim(),
		env.PA_DAEMON_CLI_ENTRY?.trim(),
		p.resolve(here, "runtime/dist/bundle/cli.js"),
		p.resolve(here, "runtime/dist/cli.js"),
		p.resolve(here, "../Resources/runtime-root/runtime/dist/bundle/cli.js"),
		p.resolve(here, "../Resources/runtime-root/runtime/dist/cli.js"),
		p.resolve(here, "../Resources/runtime/dist/bundle/cli.js"),
		p.resolve(here, "../Resources/runtime/dist/cli.js"),
		p.resolve(here, "../share/prime-agent-desktop/runtime/dist/bundle/cli.js"),
		p.resolve(here, "../share/prime-agent-desktop/runtime/dist/cli.js"),
		p.resolve(here, "../../coding-agent/dist/cli.js"),
		p.resolve(here, "../../coding-agent/dist/bundle/cli.js"),
		p.resolve(here, "../node_modules/@earendil-works/pi-coding-agent/dist/cli.js"),
	].filter((c): c is string => Boolean(c));
	for (const candidate of candidates) {
		if (existsFn(candidate)) return candidate;
	}
	return undefined;
}

export function isDesktopDaemonMode(
	env: NodeJS.ProcessEnv = process.env,
	platform: NodeJS.Platform = process.platform,
	uid: number = getCurrentUid(),
): boolean {
	if (isDesktopDaemonSocket(env.PA_DAEMON_SOCKET, platform, env, uid)) return true;
	return env.PA_DESKTOP_MODE === "1";
}

export function resolveDesktopAgentDir(
	env: NodeJS.ProcessEnv = process.env,
	platform: NodeJS.Platform = process.platform,
	homeDir?: string,
	existsFn: (p: string) => boolean = existsSync,
	uid: number = getCurrentUid(),
): string {
	const override = env.PA_DESKTOP_AGENT_DIR?.trim();
	if (override) {
		return resolveForPlatform(override, platform);
	}
	if (isDesktopDaemonMode(env, platform, uid)) {
		const p = pathFor(platform);
		return p.join(resolveDesktopHomeDir(platform, env, homeDir, existsFn), "agent-home");
	}
	return getAgentDir();
}

export function resolveDesktopSessionDir(
	env: NodeJS.ProcessEnv = process.env,
	platform: NodeJS.Platform = process.platform,
	homeDir?: string,
	existsFn: (p: string) => boolean = existsSync,
	uid: number = getCurrentUid(),
): string {
	const override = env.PA_DESKTOP_SESSION_DIR?.trim();
	if (override) {
		return resolveForPlatform(override, platform);
	}
	if (isDesktopDaemonMode(env, platform, uid)) {
		const p = pathFor(platform);
		return p.join(resolveDesktopAgentDir(env, platform, homeDir, existsFn, uid), "sessions");
	}
	const p = pathFor(platform);
	return getSessionDirEnvOverride() ?? p.join(getAgentDir(), "sessions");
}
