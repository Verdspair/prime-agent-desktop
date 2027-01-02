import { createHash, randomUUID } from "node:crypto";
import {
	closeSync,
	existsSync,
	fsyncSync,
	mkdirSync,
	openSync,
	readFileSync,
	realpathSync,
	renameSync,
	rmSync,
	statSync,
	writeSync,
} from "node:fs";
import { uptime } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { lockSync } from "proper-lockfile";
import { execFileSyncHidden, isProcessAlive } from "../utils/child-process.js";

export const SESSION_LEASES_ENABLED_ENV = "PRIME_AGENT_INTERNAL_SESSION_LEASES";
export const SESSION_LEASE_OWNER_ID_ENV = "PRIME_AGENT_INTERNAL_SESSION_LEASE_OWNER_ID";

interface SessionLeaseOwner {
	version: 1;
	token: string;
	pid: number;
	processStartId?: string;
	activeSessionId?: string;
	sessionPath: string;
	createdAt: string;
}

export class SessionAlreadyActiveError extends Error {
	readonly code = "session_already_active" as const;

	constructor(
		readonly sessionPath: string,
		readonly activeSessionId?: string,
	) {
		super(
			activeSessionId
				? `Session is already active in ${activeSessionId}: ${sessionPath}`
				: `Session is already active in another process: ${sessionPath}`,
		);
		this.name = "SessionAlreadyActiveError";
	}
}

export class SessionLease {
	private released = false;

	constructor(
		readonly sessionPath: string,
		private readonly directory: string,
		private readonly token: string,
	) {}

	release(): void {
		if (this.released) {
			return;
		}
		this.released = true;
		try {
			withLeaseGuard(this.directory, () => {
				const owner = readLeaseOwner(this.directory);
				if (typeof owner === "object" && owner.token === this.token) {
					reclaimStaleLease(this.directory);
				}
			});
		} catch {
			// Lease cleanup is best-effort. A stale owner is reclaimed by the next process.
		}
	}
}

function leasesEnabled(environment: NodeJS.ProcessEnv): boolean {
	const value = environment[SESSION_LEASES_ENABLED_ENV]?.toLowerCase();
	return value === "1" || value === "true" || value === "yes";
}

function leaseDirectory(agentDir: string, sessionPath: string): string {
	const key = createHash("sha256").update(sessionPath).digest("hex");
	return join(agentDir, "session-leases", `${key}.lock`);
}

export function canonicalSessionPath(sessionPath: string): string {
	const resolvedPath = resolve(sessionPath);
	try {
		return realpathSync(resolvedPath);
	} catch {
		try {
			return join(realpathSync(dirname(resolvedPath)), basename(resolvedPath));
		} catch {
			return resolvedPath;
		}
	}
}

// Grace margin when comparing a corrupt owner.json mtime against OS boot time.
const PRE_BOOT_CORRUPT_LEASE_SKEW_MS = 5_000;

function isFileOlderThanCurrentBoot(filePath: string): boolean {
	try {
		const mtimeMs = statSync(filePath).mtimeMs;
		const bootTimeMs = Date.now() - Math.floor(uptime() * 1000);
		return mtimeMs < bootTimeMs - PRE_BOOT_CORRUPT_LEASE_SKEW_MS;
	} catch {
		return false;
	}
}

function fsyncDirectoryBestEffort(dirPath: string): void {
	if (process.platform === "win32") return;
	let fd: number | undefined;
	try {
		fd = openSync(dirPath, "r");
		fsyncSync(fd);
	} catch {
		// Some filesystems do not support fsync on directories; file-level fsync still ran.
	} finally {
		if (fd !== undefined) {
			try {
				closeSync(fd);
			} catch {
				// Best-effort close.
			}
		}
	}
}

function writeFileDurableSync(filePath: string, content: string, mode: number): void {
	const buffer = Buffer.from(content, "utf8");
	const fd = openSync(filePath, "w", mode);
	try {
		let offset = 0;
		while (offset < buffer.length) {
			const written = writeSync(fd, buffer, offset, buffer.length - offset);
			if (written <= 0) {
				throw new Error(`Short write while persisting session lease owner file: ${filePath}`);
			}
			offset += written;
		}
		fsyncSync(fd);
	} finally {
		closeSync(fd);
	}
	fsyncDirectoryBestEffort(dirname(filePath));
}

// An unreadable owner may hold a live lease. Only a missing owner, a zero-byte
// power-loss artifact, or a pre-boot corrupt file is safely reclaimable.
function readLeaseOwner(directory: string): SessionLeaseOwner | "absent" | "unreadable" {
	const ownerPath = join(directory, "owner.json");
	let raw: string;
	try {
		raw = readFileSync(ownerPath, "utf8");
	} catch (error) {
		return (error as NodeJS.ErrnoException).code === "ENOENT" ? "absent" : "unreadable";
	}
	if (raw.trim().length === 0) {
		return "absent";
	}
	try {
		const parsed = JSON.parse(raw) as Partial<SessionLeaseOwner>;
		if (
			parsed.version !== 1 ||
			typeof parsed.token !== "string" ||
			typeof parsed.pid !== "number" ||
			typeof parsed.sessionPath !== "string" ||
			typeof parsed.createdAt !== "string"
		) {
			throw new TypeError(`Corrupt session lease owner file: ${ownerPath} (missing or invalid required fields)`);
		}
		return parsed as SessionLeaseOwner;
	} catch (error) {
		if (error instanceof SyntaxError || error instanceof TypeError) {
			if (isFileOlderThanCurrentBoot(ownerPath)) {
				return "absent";
			}
			throw new Error(`Corrupt session lease owner file: ${ownerPath} - ${error.message}`);
		}
		throw error;
	}
}

interface ProcessQueryOptions {
	env?: NodeJS.ProcessEnv;
}

type ProcessQuery = (command: string, args: string[], options?: ProcessQueryOptions) => string;

function runProcessQuery(command: string, args: string[], options?: ProcessQueryOptions): string {
	return execFileSyncHidden(command, args, {
		encoding: "utf8",
		stdio: ["ignore", "pipe", "ignore"],
		env: options?.env,
	});
}

const WINDOWS_PROCESS_START_ID_CACHE_TTL_MS = 10_000;
const WINDOWS_PROCESS_START_ID_CACHE_MAX_ENTRIES = 256;

interface WindowsProcessStartIdCacheEntry {
	startId: string;
	expiresAt: number;
}

const windowsProcessStartIdCache = new Map<number, WindowsProcessStartIdCacheEntry>();

export function clearWindowsProcessStartIdCache(): void {
	windowsProcessStartIdCache.clear();
}

export interface WindowsProcessStartIdOptions {
	useCache?: boolean;
	bypassCache?: boolean;
	ttlMs?: number;
	now?: number;
	isAlive?: (pid: number) => boolean;
}

export function getWindowsProcessStartId(
	pid: number,
	query: ProcessQuery = runProcessQuery,
	options?: WindowsProcessStartIdOptions,
): string | undefined {
	if (!Number.isInteger(pid) || pid <= 0) {
		return undefined;
	}
	const useCache = (options?.useCache ?? query === runProcessQuery) && options?.bypassCache !== true;
	const now = options?.now ?? Date.now();
	const checkAlive = options?.isAlive ?? isProcessAlive;
	if (useCache) {
		const cached = windowsProcessStartIdCache.get(pid);
		if (cached) {
			if (!checkAlive(pid)) {
				windowsProcessStartIdCache.delete(pid);
				return undefined;
			}
			if (cached.expiresAt > now) {
				return cached.startId;
			}
			windowsProcessStartIdCache.delete(pid);
		}
	}
	try {
		const startTicks = query("powershell.exe", [
			"-NoLogo",
			"-NoProfile",
			"-NonInteractive",
			"-Command",
			`([System.Diagnostics.Process]::GetProcessById(${pid})).StartTime.ToUniversalTime().Ticks`,
		]).trim();
		const startId = /^\d+$/.test(startTicks) ? `win:${startTicks}` : undefined;
		if (useCache) {
			if (startId) {
				if (windowsProcessStartIdCache.size >= WINDOWS_PROCESS_START_ID_CACHE_MAX_ENTRIES) {
					for (const [cachedPid, entry] of windowsProcessStartIdCache) {
						if (entry.expiresAt <= now) {
							windowsProcessStartIdCache.delete(cachedPid);
						}
					}
					if (windowsProcessStartIdCache.size >= WINDOWS_PROCESS_START_ID_CACHE_MAX_ENTRIES) {
						const oldestPid = windowsProcessStartIdCache.keys().next().value;
						if (oldestPid !== undefined) windowsProcessStartIdCache.delete(oldestPid);
					}
				}
				windowsProcessStartIdCache.set(pid, {
					startId,
					expiresAt: now + (options?.ttlMs ?? WINDOWS_PROCESS_START_ID_CACHE_TTL_MS),
				});
			} else {
				windowsProcessStartIdCache.delete(pid);
			}
		}
		return startId;
	} catch {
		if (useCache) {
			windowsProcessStartIdCache.delete(pid);
		}
		return undefined;
	}
}

export function getPsProcessStartId(pid: number, query: ProcessQuery = runProcessQuery): string | undefined {
	if (!Number.isInteger(pid) || pid <= 0) {
		return undefined;
	}
	try {
		// `lstart` is rendered in the subprocess timezone and locale, so pin both for a durable identity.
		const startTime = query("ps", ["-p", String(pid), "-o", "lstart="], {
			env: { ...process.env, LC_ALL: "C", LC_TIME: "C", LANG: "C", TZ: "UTC" },
		}).trim();
		return startTime ? `ps:${startTime}` : undefined;
	} catch {
		return undefined;
	}
}

export function getProcessStartId(pid: number, options?: { bypassCache?: boolean }): string | undefined {
	if (!Number.isInteger(pid) || pid <= 0) {
		return undefined;
	}
	if (process.platform === "win32") {
		return getWindowsProcessStartId(pid, runProcessQuery, options?.bypassCache ? { bypassCache: true } : undefined);
	}
	try {
		const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
		const commandEnd = stat.lastIndexOf(")");
		const fields = stat.slice(commandEnd + 2).split(" ");
		const startTime = fields[19];
		if (startTime) {
			return `proc:${startTime}`;
		}
	} catch {
		// Fall through to the portable process listing used on macOS and BSD.
	}
	return getPsProcessStartId(pid);
}

let currentProcessStartId: string | undefined;
let currentProcessStartIdRead = false;

function getCurrentProcessStartId(): string | undefined {
	if (!currentProcessStartIdRead) {
		currentProcessStartId = getProcessStartId(process.pid);
		currentProcessStartIdRead = true;
	}
	return currentProcessStartId;
}

function isLeaseOwnerAlive(owner: SessionLeaseOwner): boolean {
	if (!isProcessAlive(owner.pid)) {
		return false;
	}
	if (!owner.processStartId) {
		return true;
	}
	const currentStartId = getProcessStartId(owner.pid);
	return currentStartId === undefined || currentStartId === owner.processStartId;
}

function withLeaseGuard<T>(directory: string, action: () => T): T {
	let release: (() => void) | undefined;
	let guardCompromised = false;
	for (let attempt = 0; attempt < 100; attempt++) {
		try {
			release = lockSync(directory, {
				realpath: false,
				lockfilePath: `${directory}.guard`,
				stale: 5000,
				onCompromised: () => {
					guardCompromised = true;
				},
			});
			break;
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code !== "ELOCKED") {
				throw error;
			}
			if (attempt === 99) {
				throw new Error(`Could not coordinate session lease: ${directory}`);
			}
			Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);
		}
	}
	if (!release) {
		throw new Error(`Could not coordinate session lease: ${directory}`);
	}
	const assertGuardHeld = () => {
		if (guardCompromised) throw new Error(`Session lease guard was compromised: ${directory}`);
	};
	try {
		assertGuardHeld();
		const result = action();
		assertGuardHeld();
		return result;
	} finally {
		if (guardCompromised) {
			try {
				release();
			} catch {
				// The compromised guard no longer owns a lock that can be safely released.
			}
		} else {
			release();
		}
	}
}

export function isRenameTargetContention(
	directory: string,
	code: string | undefined,
	platform: string = process.platform,
): boolean {
	// POSIX: renameSync into an existing directory raises EEXIST or ENOTEMPTY.
	if (code === "EEXIST" || code === "ENOTEMPTY") {
		return true;
	}
	// Windows: renameSync into an existing directory raises EPERM or EACCES
	// instead of EEXIST.  Only treat them as contention when the target
	// actually exists so real permission errors still propagate.
	if ((code === "EPERM" || code === "EACCES") && platform === "win32") {
		try {
			return existsSync(directory);
		} catch {
			return false;
		}
	}
	return false;
}

function reclaimStaleLease(directory: string): boolean {
	const stalePath = `${directory}.stale-${process.pid}-${randomUUID()}`;
	const sleepBuffer = new Int32Array(new SharedArrayBuffer(4));
	for (let attempt = 1; ; attempt++) {
		try {
			renameSync(directory, stalePath);
			break;
		} catch (error) {
			const code = (error as NodeJS.ErrnoException).code;
			if (code === "ENOENT") return true;
			const transient = process.platform === "win32" && (code === "EBUSY" || code === "EPERM" || code === "EACCES");
			if (!transient || attempt >= 8) return false;
			Atomics.wait(sleepBuffer, 0, 0, 10 * attempt);
		}
	}
	try {
		rmSync(stalePath, { recursive: true, force: true, maxRetries: 8, retryDelay: 10 });
	} catch {
		// The quarantined directory no longer owns the lease path.
	}
	return true;
}

export function acquireSessionLease(
	sessionPath: string | undefined,
	agentDir: string,
	environment: NodeJS.ProcessEnv = process.env,
): SessionLease | undefined {
	if (!sessionPath || !leasesEnabled(environment)) {
		return undefined;
	}
	const canonicalPath = canonicalSessionPath(sessionPath);
	const root = join(agentDir, "session-leases");
	mkdirSync(root, { recursive: true, mode: 0o700 });
	const directory = leaseDirectory(agentDir, canonicalPath);

	return withLeaseGuard(directory, () => {
		for (let attempt = 0; attempt < 3; attempt++) {
			const token = randomUUID();
			const candidateDirectory = `${directory}.candidate-${process.pid}-${token}`;
			const owner: SessionLeaseOwner = {
				version: 1,
				token,
				pid: process.pid,
				processStartId: getCurrentProcessStartId(),
				activeSessionId: environment[SESSION_LEASE_OWNER_ID_ENV],
				sessionPath: canonicalPath,
				createdAt: new Date().toISOString(),
			};
			mkdirSync(candidateDirectory, { mode: 0o700 });
			writeFileDurableSync(join(candidateDirectory, "owner.json"), `${JSON.stringify(owner, null, 2)}\n`, 0o600);
			try {
				renameSync(candidateDirectory, directory);
				fsyncDirectoryBestEffort(root);
				return new SessionLease(canonicalPath, directory, token);
			} catch (error) {
				const err = error as NodeJS.ErrnoException;
				rmSync(candidateDirectory, { recursive: true, force: true });
				if (err.code === "ENOENT") {
					// Candidate vanished - treat as retryable race.
					continue;
				}
				if (isRenameTargetContention(directory, err.code)) {
					const existingOwner = readLeaseOwner(directory);
					if (existingOwner === "unreadable") {
						continue;
					}
					if (existingOwner !== "absent" && isLeaseOwnerAlive(existingOwner)) {
						throw new SessionAlreadyActiveError(canonicalPath, existingOwner.activeSessionId);
					}
					reclaimStaleLease(directory);
					continue;
				}
				throw error;
			}
		}

		const owner = existsSync(directory) ? readLeaseOwner(directory) : undefined;
		if (typeof owner === "object" && isLeaseOwnerAlive(owner)) {
			throw new SessionAlreadyActiveError(canonicalPath, owner.activeSessionId);
		}
		throw new Error(`Could not acquire session lease: ${canonicalPath}`);
	});
}
