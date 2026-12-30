import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, posix as posixPath, resolve, win32 as win32Path } from "node:path";
import { kernelVenvPython } from "../../coding-agent/src/core/kernel/bootstrap.js";
import {
	getCurrentUid,
	isDesktopDaemonMode,
	isDesktopDaemonSocket,
	normalizeSocketKey,
	resolveDesktopHomeDir,
} from "./desktop-paths.js";

export interface DesktopIsolationOptions {
	platform?: NodeJS.Platform;
	homeDir?: string;
	existsFn?: (p: string) => boolean;
	uid?: number;
}

function pathFor(platform: NodeJS.Platform): typeof win32Path | typeof posixPath {
	return platform === "win32" ? win32Path : posixPath;
}

/**
 * Resolve the isolated agent home for the desktop daemon, if desktop isolation is active.
 * Returns "" when running against a non-desktop daemon so callers can fall back to defaults.
 */
export function resolveDesktopAgentDir(
	env: NodeJS.ProcessEnv = process.env,
	options?: DesktopIsolationOptions,
): string {
	const explicit = env.PA_DESKTOP_AGENT_DIR?.trim();
	if (explicit) return explicit;
	const platform = options?.platform ?? process.platform;
	const uid = options?.uid ?? getCurrentUid();
	if (isDesktopDaemonMode(env, platform, uid)) {
		const p = pathFor(platform);
		return p.join(resolveDesktopHomeDir(platform, env, options?.homeDir, options?.existsFn), "agent-home");
	}
	return "";
}

/**
 * Desktop agent home applicable to a specific daemon socket.
 * Only returns a non-empty path when the target socket itself is a desktop daemon socket
 * (or matches the bridge's configured desktop socket in desktop mode).
 */
export function desktopAgentDirForSocket(
	socketPath: string | undefined,
	env: NodeJS.ProcessEnv = process.env,
	options?: DesktopIsolationOptions,
): string {
	const platform = options?.platform ?? process.platform;
	const uid = options?.uid ?? getCurrentUid();
	if (isDesktopDaemonSocket(socketPath, platform, env, uid)) {
		return resolveDesktopAgentDir({ ...env, PA_DAEMON_SOCKET: socketPath }, options);
	}
	if (
		socketPath &&
		env.PA_DAEMON_SOCKET &&
		normalizeSocketKey(socketPath, platform) === normalizeSocketKey(env.PA_DAEMON_SOCKET, platform)
	) {
		return resolveDesktopAgentDir(env, options);
	}
	return "";
}

/** Sessions directory under the desktop agent home, or "" outside desktop isolation mode. */
export function resolveDesktopSessionDir(
	env: NodeJS.ProcessEnv = process.env,
	options?: DesktopIsolationOptions,
): string {
	const agentDir = resolveDesktopAgentDir(env, options);
	if (!agentDir) return "";
	const explicitSession = env.PA_DESKTOP_SESSION_DIR?.trim();
	if (explicitSession) return explicitSession;
	const platform = options?.platform ?? process.platform;
	return pathFor(platform).join(agentDir, "sessions");
}

/**
 * Desktop sessions directory applicable to a specific daemon socket, honoring `PA_DESKTOP_SESSION_DIR`.
 * Returns "" when the target socket is not an isolated desktop daemon socket.
 */
export function desktopSessionDirForSocket(
	socketPath: string | undefined,
	env: NodeJS.ProcessEnv = process.env,
	options?: DesktopIsolationOptions,
): string {
	const agentDir = desktopAgentDirForSocket(socketPath, env, options);
	if (!agentDir) return "";
	const explicitSession = env.PA_DESKTOP_SESSION_DIR?.trim();
	if (explicitSession) return explicitSession;
	const platform = options?.platform ?? process.platform;
	return pathFor(platform).join(agentDir, "sessions");
}

/**
 * Augment a POSIX `PATH` on macOS with standard user/Homebrew/Cargo/local tool directories
 * while preserving existing entries and deduplicating. Ensures `ensureUv()` and Python kernel
 * bootstrap succeed when launched from Finder/Dock with Apple's minimal `/usr/bin:/bin:/usr/sbin:/sbin`.
 */
export function augmentDarwinPath(
	currentPath: string | undefined,
	homeDir: string = homedir(),
): string {
	const standardDirs = [
		"/opt/homebrew/bin",
		"/opt/homebrew/sbin",
		"/usr/local/bin",
		posixPath.join(homeDir, ".local", "bin"),
		posixPath.join(homeDir, ".cargo", "bin"),
	];
	const merged: string[] = [];
	const seen = new Set<string>();
	const add = (dir: string) => {
		const trimmed = dir.trim();
		if (!trimmed) return;
		const normalized = trimmed.length > 1 ? trimmed.replace(/\/+$/, "") : trimmed;
		if (!normalized || seen.has(normalized)) return;
		seen.add(normalized);
		merged.push(normalized);
	};
	for (const part of (currentPath ?? "").split(":")) {
		add(part);
	}
	for (const dir of standardDirs) {
		add(dir);
	}
	return merged.join(":");
}

function resolveDesktopVenvPython(
	desktopVenv: string,
	platform: NodeJS.Platform,
	existsFn: (p: string) => boolean,
): string | undefined {
	if (platform === "win32") {
		const py = platform === process.platform
			? kernelVenvPython(desktopVenv, platform)
			: win32Path.join(desktopVenv, "Scripts", "python.exe");
		return existsFn(py) ? py : undefined;
	}
	const primary = platform === process.platform
		? kernelVenvPython(desktopVenv, platform)
		: posixPath.join(desktopVenv, "bin", "python");
	if (existsFn(primary)) return primary;
	const py3 = posixPath.join(desktopVenv, "bin", "python3");
	if (existsFn(py3)) return py3;
	return undefined;
}

/**
 * Environment for spawning the desktop daemon so both the supervisor and session workers
 * store settings/models/auth and session transcripts under the isolated desktop agent home.
 * Never deletes or moves host session files.
 */
export function desktopDaemonEnv(
	baseEnv: NodeJS.ProcessEnv,
	options?: DesktopIsolationOptions,
): NodeJS.ProcessEnv {
	const platform = options?.platform ?? process.platform;
	const existsFn = options?.existsFn ?? existsSync;
	const p = pathFor(platform);
	const env: NodeJS.ProcessEnv = { ...baseEnv };
	const agentDir = resolveDesktopAgentDir(baseEnv, options);
	if (!agentDir) return env;

	const desktopRoot = resolveDesktopHomeDir(platform, baseEnv, options?.homeDir, existsFn);
	env.PRIME_AGENT_CODING_AGENT_DIR = agentDir;
	env.PRIME_AGENT_SESSION_DIR = baseEnv.PA_DESKTOP_SESSION_DIR?.trim() || p.join(agentDir, "sessions");
	env.PA_DESKTOP_AGENT_DIR = agentDir;
	env.PA_DESKTOP_HOME = desktopRoot;

	// Never let the desktop daemon share/bootstrap the host CLI's kernel-venv: both daemons
	// ship slightly different `prime-agent-runtime` hashes and would otherwise race to wipe
	// `kernel-venv` (unlink python.exe -> EPERM when any kernel process is running).
	// Always export PRIME_AGENT_KERNEL_VENV so first-run bootstrap targets the desktop venv,
	// and only set PRIME_AGENT_KERNEL_PYTHON when the venv executable already exists.
	const existingVenv = baseEnv.PRIME_AGENT_KERNEL_VENV?.trim();
	const keepExistingVenv = Boolean(
		existingVenv &&
		(existingVenv.toLowerCase().includes("prime-agent-desktop") || isPathInside(existingVenv, desktopRoot, platform)),
	);
	const desktopVenv = keepExistingVenv ? existingVenv! : p.join(desktopRoot, "kernel-venv");
	env.PRIME_AGENT_KERNEL_VENV = desktopVenv;

	const desktopPy = resolveDesktopVenvPython(desktopVenv, platform, existsFn);
	if (desktopPy) {
		env.PRIME_AGENT_KERNEL_PYTHON = desktopPy;
	} else {
		delete env.PRIME_AGENT_KERNEL_PYTHON;
	}
	if (platform === "darwin") {
		const resolvedHome = options?.homeDir !== undefined
			? options.homeDir
			: (baseEnv.HOME?.trim() || homedir());
		env.PATH = augmentDarwinPath(env.PATH, resolvedHome);
	}
	return env;
}

const DESKTOP_CONTROL_ENV_KEYS = [
	"PA_DESKTOP_MODE",
	"PA_DESKTOP_HOME",
	"PA_DESKTOP_RUNTIME_DIR",
	"PA_DESKTOP_AGENT_DIR",
	"PA_DESKTOP_SESSION_DIR",
	"PA_DESKTOP_PREFS_PATH",
] as const;

const DESKTOP_SCOPED_PRIME_KEYS = [
	"PRIME_AGENT_CODING_AGENT_DIR",
	"PRIME_AGENT_SESSION_DIR",
	"PRIME_AGENT_KERNEL_VENV",
	"PRIME_AGENT_KERNEL_PYTHON",
] as const;

/**
 * Compute the daemon launch/worker environment for a specific target socket.
 * - For desktop sockets: applies full desktop isolation (`desktopDaemonEnv`).
 * - For non-desktop (Host) sockets: strips desktop-only env vars so desktop mode never leaks
 *   `PRIME_AGENT_CODING_AGENT_DIR`, `PRIME_AGENT_SESSION_DIR`, or `PRIME_AGENT_KERNEL_*` into Host.
 */
export function daemonEnvForSocket(
	socketPath: string | undefined,
	baseEnv: NodeJS.ProcessEnv = process.env,
	options?: DesktopIsolationOptions,
): NodeJS.ProcessEnv {
	const platform = options?.platform ?? process.platform;
	const existsFn = options?.existsFn ?? existsSync;
	const uid = options?.uid ?? getCurrentUid();

	if (desktopAgentDirForSocket(socketPath, baseEnv, options)) {
		return desktopDaemonEnv(
			socketPath ? { ...baseEnv, PA_DAEMON_SOCKET: socketPath } : baseEnv,
			options,
		);
	}

	const env: NodeJS.ProcessEnv = { ...baseEnv };
	const desktopRoot = resolveDesktopHomeDir(platform, baseEnv, options?.homeDir, existsFn);
	const desktopAgent = resolveDesktopAgentDir(baseEnv, options);
	const wasDesktopMode = isDesktopDaemonMode(baseEnv, platform, uid) || Boolean(baseEnv.PA_DESKTOP_AGENT_DIR?.trim());

	for (const key of DESKTOP_CONTROL_ENV_KEYS) {
		delete env[key];
	}
	if (socketPath) {
		env.PA_DAEMON_SOCKET = socketPath;
	} else if (isDesktopDaemonSocket(env.PA_DAEMON_SOCKET, platform, baseEnv, uid)) {
		delete env.PA_DAEMON_SOCKET;
	}

	for (const key of DESKTOP_SCOPED_PRIME_KEYS) {
		const val = env[key];
		if (!val) continue;
		const pointsIntoDesktop =
			val.toLowerCase().includes("prime-agent-desktop") ||
			isPathInside(val, desktopRoot, platform) ||
			(desktopAgent ? isPathInside(val, desktopAgent, platform) : false);
		if (wasDesktopMode || pointsIntoDesktop) {
			delete env[key];
		}
	}
	return env;
}

/**
 * Create the desktop agent-home (and its empty sessions/ directory) on first start and seed
 * non-session config templates (models.json, auth.json, settings.json) from the host agent home.
 * Never copies or modifies the host sessions/ directory. Existing desktop files are never overwritten.
 * On POSIX, enforces `0o700` on `agent-home` / `sessions` and `0o600` on copied config/secret files.
 */
export function prepareDesktopAgentHome(
	env: NodeJS.ProcessEnv = process.env,
	hostAgentDir: string = join(homedir(), ".prime", "agent"),
): string {
	const agentDir = resolveDesktopAgentDir(env);
	if (!agentDir) return "";
	const isPosix = process.platform !== "win32";
	const sessionsDir = resolveDesktopSessionDir(env) || join(agentDir, "sessions");
	mkdirSync(agentDir, { recursive: true, ...(isPosix ? { mode: 0o700 } : {}) });
	mkdirSync(sessionsDir, { recursive: true, ...(isPosix ? { mode: 0o700 } : {}) });
	if (isPosix) {
		try { chmodSync(agentDir, 0o700); } catch { /* ignore */ }
		try { chmodSync(sessionsDir, 0o700); } catch { /* ignore */ }
	}
	for (const fileName of ["models.json", "auth.json", "settings.json"] as const) {
		const dest = join(agentDir, fileName);
		if (existsSync(dest)) continue;
		const source = join(hostAgentDir, fileName);
		if (!existsSync(source)) continue;
		try {
			if (fileName === "settings.json") {
				// Drop any host sessionDir override from the seeded copy; PRIME_AGENT_SESSION_DIR also enforces it.
				const parsed = JSON.parse(readFileSync(source, "utf8")) as Record<string, unknown>;
				if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
					delete parsed.sessionDir;
					writeFileSync(dest, `${JSON.stringify(parsed, null, 2)}\n`, {
						encoding: "utf8",
						...(isPosix ? { mode: 0o600 } : {}),
					});
					if (isPosix) {
						try { chmodSync(dest, 0o600); } catch { /* ignore */ }
					}
					continue;
				}
			}
			copyFileSync(source, dest);
			if (isPosix) {
				try { chmodSync(dest, 0o600); } catch { /* ignore */ }
			}
		} catch {
			// Best-effort template seeding: daemon startup still works with defaults.
		}
	}
	return agentDir;
}

export const seedDesktopAgentHome = prepareDesktopAgentHome;

function isNonEmptyString(value: unknown): value is string {
	return typeof value === "string" && value.trim().length > 0;
}

/**
 * Resolve symlinks via `realpathSync` with a graceful ancestor fallback for non-existent paths,
 * so macOS `/var` -> `/private/var` and `/tmp` -> `/private/tmp` compare consistently even
 * for paths that do not exist yet.
 */
export function resolveRealPathWithFallback(
	filePath: string,
	platform: NodeJS.Platform = process.platform,
): string {
	const p = pathFor(platform);
	const abs = platform === process.platform || p.isAbsolute(filePath)
		? p.resolve(filePath)
		: p.normalize(filePath);
	if (platform !== process.platform) {
		return abs;
	}
	const tail: string[] = [];
	let cur = abs;
	while (true) {
		try {
			const real = realpathSync.native ? realpathSync.native(cur) : realpathSync(cur);
			return tail.length > 0 ? p.join(real, ...tail.reverse()) : real;
		} catch {
			const parent = p.dirname(cur);
			if (parent === cur) return abs;
			tail.push(p.basename(cur));
			cur = parent;
		}
	}
}

function canonicalForCompare(filePath: string, platform: NodeJS.Platform = process.platform): string {
	const resolved = resolveRealPathWithFallback(filePath, platform);
	return platform === "win32" ? resolved.toLowerCase() : resolved;
}

export function isPathInside(
	candidate: string,
	root: string,
	platform: NodeJS.Platform = process.platform,
): boolean {
	const p = pathFor(platform);
	const normRoot = canonicalForCompare(root, platform);
	const normCandidate = canonicalForCompare(candidate, platform);
	const rel = p.relative(normRoot, normCandidate);
	return rel === "" || (rel !== ".." && !rel.startsWith(`..${p.sep}`) && !p.isAbsolute(rel));
}

function looksLikePath(value: string): boolean {
	return value.includes("/") || value.includes("\\");
}

function itemFile(item: Record<string, unknown>): string | undefined {
	for (const key of ["sessionFile", "sessionPath", "path"]) {
		const value = item[key];
		if (isNonEmptyString(value)) return value;
	}
	return undefined;
}

function isKeptByKeys(
	item: Record<string, unknown>,
	file: string | undefined,
	keepKeys: Set<string>,
): boolean {
	for (const key of ["key", "activeSessionId", "sessionId", "id"]) {
		const value = item[key];
		if (isNonEmptyString(value) && keepKeys.has(value)) return true;
	}
	if (file) {
		if (keepKeys.has(file)) return true;
		const canon = canonicalForCompare(file);
		for (const k of keepKeys) {
			if (looksLikePath(k) && canonicalForCompare(k) === canon) return true;
		}
	}
	return false;
}

/**
 * Pure display-layer filter for desktop isolation.
 * Drops entries whose session file lives outside <desktopAgentDir>/sessions or
 * <desktopAgentDir>/session-artifacts (where RLM subagent transcripts persist) unless the entry
 * belongs to a currently open GUI session listed in keepKeys. Keeps active runtime sessions
 * that have no session file. Never touches files on disk and never mutates the input array.
 */
export function filterSessionsForDesktopAgentDir<T>(
	items: T[],
	desktopAgentDir: string,
	keepKeys?: Set<string>,
	desktopSessionDir?: string,
): T[] {
	if (!desktopAgentDir || !desktopAgentDir.trim() || !Array.isArray(items)) return items;
	const resolvedAgentDir = resolve(desktopAgentDir);
	const explicitSessionDir = desktopSessionDir?.trim() || process.env.PA_DESKTOP_SESSION_DIR?.trim();
	const defaultSessionsRoot = join(resolvedAgentDir, "sessions");
	const sessionsRoot = explicitSessionDir ? resolve(explicitSessionDir) : defaultSessionsRoot;
	const artifactsRoot = join(resolvedAgentDir, "session-artifacts");

	return items.filter((raw) => {
		if (!raw || typeof raw !== "object") return false;
		const item = raw as Record<string, unknown>;
		const file = itemFile(item);
		if (keepKeys && isKeptByKeys(item, file, keepKeys)) return true;
		if (!file) return true;
		return (
			isPathInside(file, sessionsRoot) ||
			isPathInside(file, defaultSessionsRoot) ||
			isPathInside(file, artifactsRoot)
		);
	});
}
