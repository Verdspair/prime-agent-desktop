import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { isAbsolute, join, relative, resolve } from "node:path";

/**
 * Resolve the isolated agent home for the desktop daemon, if desktop isolation is active.
 * Returns "" when running against a non-desktop daemon so callers can fall back to defaults.
 */
export function resolveDesktopAgentDir(env: NodeJS.ProcessEnv = process.env): string {
	const explicit = env.PA_DESKTOP_AGENT_DIR?.trim();
	if (explicit) return explicit;
	const socket = env.PA_DAEMON_SOCKET ?? "";
	if (socket.toLowerCase().includes("prime-agent-desktop") || env.PA_DESKTOP_MODE === "1") {
		return join(homedir(), ".local", "share", "prime-agent-desktop", "agent-home");
	}
	return "";
}

/**
 * Desktop agent home applicable to a specific daemon socket.
 * Only returns a non-empty path when the target socket itself is a desktop daemon socket
 * (or matches the bridge's configured desktop socket in desktop mode).
 */
export function desktopAgentDirForSocket(socketPath: string | undefined, env: NodeJS.ProcessEnv = process.env): string {
	if (typeof socketPath === "string" && socketPath.toLowerCase().includes("prime-agent-desktop")) {
		return resolveDesktopAgentDir({ ...env, PA_DAEMON_SOCKET: socketPath });
	}
	if (socketPath && env.PA_DAEMON_SOCKET && socketPath.trim().toLowerCase() === env.PA_DAEMON_SOCKET.trim().toLowerCase()) {
		return resolveDesktopAgentDir(env);
	}
	return "";
}

/** Sessions directory under the desktop agent home, or "" outside desktop isolation mode. */
export function resolveDesktopSessionDir(env: NodeJS.ProcessEnv = process.env): string {
	const agentDir = resolveDesktopAgentDir(env);
	return agentDir ? join(agentDir, "sessions") : "";
}

/**
 * Environment for spawning the desktop daemon so both the supervisor and session workers
 * store settings/models/auth and session transcripts under the isolated desktop agent home.
 * Never deletes or moves host session files.
 */
export function desktopDaemonEnv(baseEnv: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
	const env: NodeJS.ProcessEnv = { ...baseEnv };
	const agentDir = resolveDesktopAgentDir(baseEnv);
	if (!agentDir) return env;
	env.PRIME_AGENT_CODING_AGENT_DIR = agentDir;
	env.PRIME_AGENT_SESSION_DIR = join(agentDir, "sessions");
	env.PA_DESKTOP_AGENT_DIR = agentDir;

	// Never let the desktop daemon share/bootstrap the host CLI's kernel-venv: both daemons
	// ship slightly different `prime-agent-runtime` hashes and would otherwise race to wipe
	// `kernel-venv` (unlink python.exe -> EPERM when any kernel process is running).
	const desktopRoot = join(homedir(), ".local", "share", "prime-agent-desktop");
	const desktopVenv = baseEnv.PRIME_AGENT_KERNEL_VENV && baseEnv.PRIME_AGENT_KERNEL_VENV.toLowerCase().includes("prime-agent-desktop")
		? baseEnv.PRIME_AGENT_KERNEL_VENV
		: join(desktopRoot, "kernel-venv");
	const desktopPy = join(desktopVenv, "Scripts", "python.exe");
	if (existsSync(desktopPy)) {
		env.PRIME_AGENT_KERNEL_VENV = desktopVenv;
		env.PRIME_AGENT_KERNEL_PYTHON = desktopPy;
	}
	return env;
}

/**
 * Create the desktop agent-home (and its empty sessions/ directory) on first start and seed
 * non-session config templates (models.json, auth.json, settings.json) from the host agent home.
 * Never copies or modifies the host sessions/ directory. Existing desktop files are never overwritten.
 */
export function prepareDesktopAgentHome(
	env: NodeJS.ProcessEnv = process.env,
	hostAgentDir: string = join(homedir(), ".prime", "agent"),
): string {
	const agentDir = resolveDesktopAgentDir(env);
	if (!agentDir) return "";
	mkdirSync(agentDir, { recursive: true });
	mkdirSync(join(agentDir, "sessions"), { recursive: true });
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
					writeFileSync(dest, `${JSON.stringify(parsed, null, 2)}\n`, "utf8");
					continue;
				}
			}
			copyFileSync(source, dest);
		} catch {
			// Best-effort template seeding: daemon startup still works with defaults.
		}
	}
	return agentDir;
}

function isNonEmptyString(value: unknown): value is string {
	return typeof value === "string" && value.trim().length > 0;
}

function canonicalForCompare(filePath: string): string {
	const resolved = resolve(filePath);
	return process.platform === "win32" ? resolved.toLowerCase() : resolved;
}

function isPathInside(childPath: string, parentDir: string): boolean {
	const rel = relative(resolve(parentDir), resolve(childPath));
	return rel === "" || (!rel.startsWith("..") && !isAbsolute(rel));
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
 * Drops entries whose session file lives outside <desktopAgentDir>/sessions unless the entry
 * belongs to a currently open GUI session listed in keepKeys. Keeps active runtime sessions
 * that have no session file. Never touches files on disk and never mutates the input array.
 */
export function filterSessionsForDesktopAgentDir<T>(
	items: T[],
	desktopAgentDir: string,
	keepKeys?: Set<string>,
): T[] {
	if (!desktopAgentDir || !desktopAgentDir.trim() || !Array.isArray(items)) return items;
	const sessionsRoot = join(resolve(desktopAgentDir), "sessions");

	return items.filter((raw) => {
		if (!raw || typeof raw !== "object") return false;
		const item = raw as Record<string, unknown>;
		const file = itemFile(item);
		if (keepKeys && isKeptByKeys(item, file, keepKeys)) return true;
		if (!file) return true;
		return isPathInside(file, sessionsRoot);
	});
}
