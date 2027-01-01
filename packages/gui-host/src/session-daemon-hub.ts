import { execFile } from "node:child_process";
import { existsSync, promises as fsp } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { ensureInteractiveDaemonRunning } from "../../coding-agent/src/cli/daemon-launch.js";
import { getAgentDir } from "../../coding-agent/src/config.js";
import { exportFromFile } from "../../coding-agent/src/core/export-html/index.js";
import {
	type ExportSessionBundleResult,
	exportSessionBundle,
	type ImportSessionBundleResult,
	importSessionBundle,
	SESSION_BUNDLE_EXTENSION,
} from "../../coding-agent/src/core/session-bundle.js";
import { loadEntriesFromFileAsync } from "../../coding-agent/src/core/session-manager.js";
import { DaemonClient } from "../../coding-agent/src/modes/daemon/daemon-client.js";
import { defaultDaemonSocketDir, defaultDaemonSocketPath } from "../../coding-agent/src/modes/daemon/daemon-socket.js";
import type { BridgeDaemonClient } from "./daemon-bridge.js";
import {
	daemonEnvForSocket,
	desktopAgentDirForSocket,
	desktopSessionDirForSocket,
	filterSessionsForDesktopAgentDir,
	prepareDesktopAgentHome,
	resolveDesktopSessionDir as resolveIsolatedDesktopSessionDir,
	resolveRealPathWithFallback,
} from "./daemon-isolation.js";
import {
	ensurePrivateSocketDir,
	isDesktopDaemonSocket,
	normalizeSocketKey,
	resolveBundledCliEntry,
	resolveDesktopAgentDir,
	resolveDesktopBridgeEndpoint,
	resolveDesktopDaemonSocket,
	resolveDesktopPrefsPath,
	resolveDesktopRuntimeDir,
	validateUnixSocketPathLength,
} from "./desktop-paths.js";
import { BridgeError, isRecord, requireString } from "./protocol.js";
import { readJsonRecord, setByDotPathSafe, withSettingsWriteLock, writeJsonAtomic } from "./settings-store.js";

export { normalizeSocketKey, resolveDesktopPrefsPath };
export const DESKTOP_DAEMON_SOCKET = resolveDesktopDaemonSocket();

export interface HubDeps {
	getSocketPath: () => string;
	setSocketPath: (socketPath: string) => void;
	getPrimaryCwd: () => string;
	setPrimaryCwd: (cwd: string) => void;
	getPrimaryActiveSessionId: () => string | undefined;
	clearPrimaryIf: (sessionIds: Array<string | undefined>) => void;
	ensureDaemon: () => Promise<void>;
	ensureClient: () => Promise<BridgeDaemonClient>;
	closeAllConnectionsForSwitch: () => void;
	attachPrimaryAfterSwitch?: (options: {
		activeSessionId?: string;
		cwd?: string;
	}) => Promise<{ activeSessionId?: string; cwd?: string }>;
	detachEntryForDeletion: (entry: { key: string; connection: { dispose(): Promise<void> } }) => void;
	entriesSnapshot: () => Iterable<{
		sessionFile?: string;
		activeSessionId?: string;
		sessionId?: string;
		key: string;
		connection: { dispose(): Promise<void> };
	}>;
	watchersCloseForSession: (...ids: (string | undefined)[]) => void;
	listActiveSummaries: (client: BridgeDaemonClient) => Promise<Record<string, unknown>[]>;
	push: (event: string, data: unknown, sessionId?: string) => void;
}

export type DesktopPrefs = {
	[key: string]: unknown;
	preferredDaemonSocket?: string;
	daemonLabels?: Record<string, string>;
	sessionFilterScope?: string;
};

let prefsWriteQueue: Promise<unknown> = Promise.resolve();

export async function readDesktopPrefs(): Promise<DesktopPrefs> {
	return readJsonRecord(resolveDesktopPrefsPath()) as Promise<DesktopPrefs>;
}

export async function mergeDesktopPrefs(patch: Record<string, unknown>): Promise<DesktopPrefs> {
	const run = async (): Promise<DesktopPrefs> => {
		const filePath = resolveDesktopPrefsPath();
		const current = await readJsonRecord(filePath);
		const next: Record<string, unknown> = { ...current, ...patch };
		if (isRecord(current.daemonLabels) || isRecord(patch.daemonLabels)) {
			next.daemonLabels = {
				...(isRecord(current.daemonLabels) ? current.daemonLabels : {}),
				...(isRecord(patch.daemonLabels) ? patch.daemonLabels : {}),
			};
		}
		await writeJsonAtomic(filePath, next);
		return next;
	};
	const result = prefsWriteQueue.then(run, run);
	prefsWriteQueue = result.catch(() => undefined);
	return result;
}

function inferDaemonLabel(socketPath: string, defaultSocket: string, prefs: DesktopPrefs): string {
	const labels = prefs.daemonLabels;
	if (isRecord(labels)) {
		if (typeof labels[socketPath] === "string" && labels[socketPath].trim()) return labels[socketPath].trim();
		const key = normalizeSocketKey(socketPath);
		for (const [k, v] of Object.entries(labels)) {
			if (normalizeSocketKey(k) === key && typeof v === "string" && v.trim()) return v.trim();
		}
	}
	if (normalizeSocketKey(socketPath) === normalizeSocketKey(defaultSocket)) return "Host";
	if (isDesktopDaemonSocket(socketPath) || socketPath.toLowerCase().includes("desktop")) return "Desktop";
	const short = socketPath.split(/[\\/]/).filter(Boolean).pop() ?? socketPath;
	return short.replace(/^prime-agent-/, "").replace(/-daemon$/, "") || socketPath;
}

function shortTimeout<T>(promise: Promise<T>, ms: number, label: string): Promise<T> {
	return new Promise<T>((resolveP, rejectP) => {
		const timer = setTimeout(() => rejectP(new BridgeError("timeout", `${label} timed out after ${ms}ms`)), ms);
		if (typeof timer.unref === "function") timer.unref();
		promise.then(
			(v) => {
				clearTimeout(timer);
				resolveP(v);
			},
			(e) => {
				clearTimeout(timer);
				rejectP(e);
			},
		);
	});
}

function canonicalFile(p: string): string {
	const r = resolveRealPathWithFallback(p);
	return process.platform === "win32" ? r.replace(/\//g, "\\").toLowerCase() : r;
}

function isBridgeEndpointSocket(socketPath: string): boolean {
	const bridgeKey = normalizeSocketKey(resolveDesktopBridgeEndpoint());
	if (bridgeKey && normalizeSocketKey(socketPath) === bridgeKey) return true;
	const base = basename(socketPath);
	return base === "gui.sock" || base.startsWith("prime-agent-gui");
}

async function scanPosixSocketDirectory(dir: string): Promise<string[]> {
	if (!dir || process.platform === "win32") return [];
	const found: string[] = [];
	try {
		const entries = await fsp.readdir(dir);
		await Promise.all(
			entries.map(async (entry) => {
				const full = join(dir, entry);
				if (isBridgeEndpointSocket(full)) return;
				try {
					const st = await fsp.lstat(full);
					if (st.isSocket()) found.push(full);
				} catch {
					// ignore disappearing/unreadable entry
				}
			}),
		);
	} catch {
		// directory does not exist or is unreadable
	}
	return found;
}

async function discoverPosixCandidateSockets(): Promise<string[]> {
	if (process.platform === "win32") return [];
	const results = new Set<string>();
	const dirs = new Set<string>([defaultDaemonSocketDir(), resolveDesktopRuntimeDir()].filter(Boolean));
	const dirLists = await Promise.all([...dirs].map((d) => scanPosixSocketDirectory(d)));
	for (const list of dirLists) {
		for (const sock of list) results.add(sock);
	}
	// On Linux, also check `ss -lxp` asynchronously (non-blocking, bounded timeout) for custom sockets.
	if (process.platform === "linux") {
		try {
			const stdout = await new Promise<string>((resolveOut) => {
				execFile("ss", ["-lxp"], { encoding: "utf8", timeout: 1500, maxBuffer: 2 * 1024 * 1024 }, (err, out) => {
					resolveOut(!err && typeof out === "string" ? out : "");
				});
			});
			for (const line of stdout.split("\n")) {
				if (!line.includes("prime-agent") && !line.includes("daemon.sock")) continue;
				for (const match of line.matchAll(/(\/[^\s'"]+\.sock)\b/g)) {
					const sock = match[1];
					if (sock && !isBridgeEndpointSocket(sock)) results.add(sock);
				}
			}
		} catch {
			// ss unavailable or timed out; directory scan above still covers standard daemons.
		}
	}
	return [...results];
}

export class HubRpcManager {
	constructor(private readonly deps: HubDeps) {}

	async startupPreferredDaemon(): Promise<void> {
		if (process.env.PA_DAEMON_SOCKET) return;
		const prefs = await readDesktopPrefs().catch(() => ({}) as DesktopPrefs);
		const preferred = typeof prefs.preferredDaemonSocket === "string" ? prefs.preferredDaemonSocket.trim() : "";
		if (preferred) {
			this.deps.setSocketPath(preferred);
		}
	}

	async handle(method: string, params: Record<string, unknown>): Promise<unknown> {
		switch (method) {
			case "daemons.list":
				return this.daemonsList(params);
			case "daemons.connect":
				return this.daemonsConnect(params);
			case "daemons.connections":
				return this.daemonsConnections(params);
			case "session.delete_saved":
				return this.sessionDeleteSaved(params);
			case "session.export":
				return this.sessionExport(params);
			case "session.import":
				return this.sessionImport(params);
			case "session.stats_detail":
				return this.sessionStatsDetail(params);
			case "sessions.list":
				return this.sessionsListAnnotated(params);
			case "sessions.saved":
				return this.sessionsSavedAnnotated(params);
			case "settings.get":
				return this.settingsGet(params);
			case "settings.set":
				return this.settingsSet(params);
			case "desktop.prefs.get":
				return { prefs: await readDesktopPrefs() };
			case "desktop.prefs.set": {
				const key = requireString(params.key, "key");
				const prefs = await mergeDesktopPrefs({ [key]: params.value });
				return { saved: true, prefs, value: params.value };
			}
			default:
				throw new BridgeError("method_not_found", `Unknown hub method: ${method}`);
		}
	}

	private clientLabel(socketPath: string, prefs: DesktopPrefs): string {
		return inferDaemonLabel(socketPath, defaultDaemonSocketPath(), prefs);
	}

	private createAdHocClient(socketPath: string): DaemonClient {
		return new DaemonClient(socketPath);
	}

	private async probeSocketReadOnly(
		socketPath: string,
		timeoutMs = 1200,
	): Promise<Record<string, unknown> | undefined> {
		const client = this.createAdHocClient(socketPath);
		try {
			await client.connect(timeoutMs);
			const listRes = await client.request({ type: "list" }, timeoutMs).catch(() => undefined);
			const sessions =
				listRes?.success && isRecord(listRes.data) && Array.isArray(listRes.data.sessions)
					? listRes.data.sessions
					: [];
			const hello = client.hello as unknown as Record<string, unknown> | undefined;
			const version = hello && (typeof hello.appVersion === "string" ? hello.appVersion : undefined);
			const supervisorPid = hello && typeof hello.supervisorPid === "number" ? hello.supervisorPid : undefined;
			return {
				socketPath,
				sessionCount: sessions.length,
				...(version ? { version } : {}),
				...(supervisorPid !== undefined ? { pid: supervisorPid } : {}),
			};
		} catch {
			return undefined;
		} finally {
			try {
				client.close();
			} catch {
				/* ignore */
			}
		}
	}

	async daemonsList(_params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const defaultSocket = defaultDaemonSocketPath();
		const activeSocket = this.deps.getSocketPath();
		const prefs = await readDesktopPrefs().catch(() => ({}) as DesktopPrefs);

		const desktopSocket = resolveDesktopDaemonSocket();
		const candidates = new Set<string>([activeSocket, desktopSocket, defaultSocket]);
		if (typeof prefs.preferredDaemonSocket === "string" && prefs.preferredDaemonSocket.trim()) {
			candidates.add(prefs.preferredDaemonSocket.trim());
		}
		if (isRecord(prefs.daemonLabels)) {
			for (const k of Object.keys(prefs.daemonLabels)) candidates.add(k);
		}
		// Discover POSIX Unix domain sockets asynchronously (never calling blocking spawnSync lsof/ss).
		if (process.platform !== "win32") {
			const extraSockets = await shortTimeout(
				discoverPosixCandidateSockets(),
				2500,
				"discoverPosixCandidateSockets",
			).catch(() => []);
			for (const sock of extraSockets) {
				candidates.add(sock);
			}
		}
		const probeResults = await Promise.all([...candidates].map((s) => this.probeSocketReadOnly(s, 1500)));
		const byNorm = new Map<string, Record<string, unknown>>();
		for (const item of probeResults) {
			if (!item) continue;
			const sp = String(item.socketPath);
			const k = normalizeSocketKey(sp);
			byNorm.set(k, {
				...item,
				source: normalizeSocketKey(sp) === normalizeSocketKey(activeSocket) ? "active" : "discovered",
			});
		}

		const activeKey = normalizeSocketKey(activeSocket);
		if (!byNorm.has(activeKey)) {
			byNorm.set(activeKey, { socketPath: activeSocket, source: "active" });
		}

		const daemons = [...byNorm.values()].map((d) => {
			const sp = String(d.socketPath);
			const isDefault = normalizeSocketKey(sp) === normalizeSocketKey(defaultSocket);
			const isActive = normalizeSocketKey(sp) === activeKey;
			return {
				...d,
				socketPath: sp,
				label: this.clientLabel(sp, prefs),
				isDefault,
				isActive,
				isCurrentConnected: isActive,
			};
		});
		daemons.sort((a, b) => {
			if (a.isActive !== b.isActive) return a.isActive ? -1 : 1;
			if (a.isDefault !== b.isDefault) return a.isDefault ? -1 : 1;
			return String(a.label).localeCompare(String(b.label));
		});
		return { activeSocket, daemons };
	}

	private async daemonsConnect(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const socketPath = requireString(params.socketPath, "socketPath");
		const label = typeof params.label === "string" ? params.label.trim() : "";
		const prefsPatch: Record<string, unknown> = { preferredDaemonSocket: socketPath };
		if (label) prefsPatch.daemonLabels = { [socketPath]: label };

		// Verify target reachable before touching current primary connection.
		let probe = await this.probeSocketReadOnly(socketPath, 2500);
		if (!probe) {
			const isPipeLike =
				process.platform === "win32"
					? socketPath.toLowerCase().startsWith("\\\\.\\pipe\\")
					: socketPath.startsWith("/");
			if (!isPipeLike) {
				throw new BridgeError("daemon_unreachable", `Daemon is not running or unreachable at ${socketPath}`);
			}
			// Never auto-spawn onto default Host socket (avoid hijacking host TUI default pipe); desktop or explicit pipe ok.
			const defaultHostSocket = defaultDaemonSocketPath();
			if (normalizeSocketKey(socketPath) === normalizeSocketKey(defaultHostSocket)) {
				throw new BridgeError("daemon_unreachable", `Host daemon is not running at ${socketPath}`);
			}
			const prevArgv1 = process.argv[1];
			const prevExecArgv = process.execArgv;
			if (!process.env.PA_DAEMON_USE_CURRENT_ENTRY) {
				const here = dirname(fileURLToPath(import.meta.url));
				const cliEntry =
					process.env.PA_DAEMON_CLI_ENTRY || process.env.PA_CLI_ENTRY || resolveBundledCliEntry(here, process.env);
				if (cliEntry) {
					process.argv[1] = cliEntry;
					process.execArgv = [];
				}
			}
			try {
				const launchEnv = daemonEnvForSocket(socketPath, process.env);
				if (desktopAgentDirForSocket(socketPath, process.env)) {
					prepareDesktopAgentHome(launchEnv);
				}
				if (process.platform !== "win32") {
					validateUnixSocketPathLength(socketPath, process.platform);
					ensurePrivateSocketDir(socketPath, process.platform);
				}
				await shortTimeout(
					ensureInteractiveDaemonRunning(socketPath, this.deps.getPrimaryCwd(), launchEnv),
					25_000,
					`ensure daemon ${socketPath}`,
				);
			} catch (err) {
				throw new BridgeError(
					"daemon_unreachable",
					`Daemon at ${socketPath} is not running and could not be started: ${err instanceof Error ? err.message : String(err)}`,
				);
			} finally {
				process.argv[1] = prevArgv1 as string;
				process.execArgv = prevExecArgv;
			}
			probe = await this.probeSocketReadOnly(socketPath, 5000);
			if (!probe) {
				throw new BridgeError("daemon_unreachable", `Daemon at ${socketPath} did not become reachable`);
			}
		}

		await mergeDesktopPrefs(prefsPatch);

		const prevSocket = this.deps.getSocketPath();
		if (normalizeSocketKey(prevSocket) !== normalizeSocketKey(socketPath)) {
			this.deps.closeAllConnectionsForSwitch();
			this.deps.setSocketPath(socketPath);
		}

		const client = await this.deps.ensureClient();

		let activeSessionId: string | undefined;
		let cwd: string | undefined;
		try {
			const listRes = await client.request({ type: "list" }, 10_000);
			const active =
				listRes.success && isRecord(listRes.data) && Array.isArray(listRes.data.sessions)
					? (listRes.data.sessions.filter(isRecord) as Record<string, unknown>[])
					: [];
			const preferredSummary =
				active.find((s) => s.runtimeKind !== "subagent" && typeof s.activeSessionId === "string") ??
				active.find((s) => typeof s.activeSessionId === "string");
			if (preferredSummary) {
				if (typeof preferredSummary.cwd === "string" && preferredSummary.cwd) {
					cwd = preferredSummary.cwd;
					this.deps.setPrimaryCwd(cwd);
				}
				if (typeof preferredSummary.activeSessionId === "string") {
					activeSessionId = preferredSummary.activeSessionId;
				}
			}
		} catch {
			// Connected even if list timed out.
		}

		if (this.deps.attachPrimaryAfterSwitch) {
			const attached = await this.deps.attachPrimaryAfterSwitch({ activeSessionId, cwd });
			if (attached) {
				activeSessionId = attached.activeSessionId;
				if (attached.cwd) {
					cwd = attached.cwd;
					this.deps.setPrimaryCwd(cwd);
				}
			}
		}

		this.deps.push("daemon.switched", {
			socketPath,
			previousSocket: prevSocket,
			activeSessionId,
			label: label || undefined,
		});
		this.deps.push("roster.update", { changed: [] });
		if (activeSessionId) {
			this.deps.push(
				"daemon.ready",
				{ activeSessionId, cwd: cwd ?? this.deps.getPrimaryCwd(), socketPath },
				activeSessionId,
			);
		}
		return { connected: true, socketPath, activeSessionId };
	}

	private resolveSessionFilterScope(
		params: Record<string, unknown>,
		prefs: DesktopPrefs,
	): "all_daemons" | "active_daemon" | "desktop_only" {
		const raw =
			typeof params.sessionFilterScope === "string" && params.sessionFilterScope.trim()
				? params.sessionFilterScope.trim()
				: typeof prefs.sessionFilterScope === "string" && prefs.sessionFilterScope.trim()
					? prefs.sessionFilterScope.trim()
					: "active_daemon";
		if (raw === "all_daemons") return "all_daemons";
		if (raw === "desktop_only") return "desktop_only";
		return "active_daemon";
	}

	private buildDesktopKeepKeys(): Set<string> {
		const keep = new Set<string>();
		for (const e of this.deps.entriesSnapshot()) {
			if (e.key) keep.add(e.key);
			if (e.activeSessionId) keep.add(e.activeSessionId);
			if (e.sessionId) keep.add(e.sessionId);
			if (e.sessionFile) keep.add(e.sessionFile);
		}
		return keep;
	}

	private async daemonsConnections(params: Record<string, unknown>): Promise<{
		sessions: Record<string, unknown>[];
		activeSessions: Record<string, unknown>[];
		daemons: Array<Record<string, unknown>>;
		errors: Array<{ socketPath: string; error: string }>;
	}> {
		const list = (await this.daemonsList({})) as { daemons: Array<Record<string, unknown>> };
		const prefs = await readDesktopPrefs().catch(() => ({}) as DesktopPrefs);
		const activeSocket = this.deps.getSocketPath();
		const activeKey = normalizeSocketKey(activeSocket);
		const scope = typeof params.scope === "string" && params.scope.trim() ? params.scope.trim() : "all";
		const explicitCwd = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : undefined;
		const errors: Array<{ socketPath: string; error: string }> = [];
		const perDaemon = await Promise.all(
			list.daemons.map(async (d) => {
				const sp = String(d.socketPath);
				const label = this.clientLabel(sp, prefs);
				const isActiveDaemon = normalizeSocketKey(sp) === activeKey;
				if (isActiveDaemon) {
					const savedOut: Record<string, unknown>[] = [];
					const activeOut: Record<string, unknown>[] = [];
					try {
						const saved = await this.sessionsSavedForSocket(
							sp,
							{ scope, ...(explicitCwd ? { cwd: explicitCwd } : {}) },
							prefs,
							{
								forceDesktopFilter: false,
								includeDaemons: false,
							},
						);
						savedOut.push(...saved.sessions);
						const active = (await this.sessionsListAnnotated({ daemonSocket: sp })) as {
							sessions: Record<string, unknown>[];
						};
						activeOut.push(...active.sessions);
					} catch (err) {
						errors.push({ socketPath: sp, error: err instanceof Error ? err.message : String(err) });
					}
					return { isActiveDaemon, saved: savedOut, active: activeOut };
				}
				const savedOut: Record<string, unknown>[] = [];
				const activeOut: Record<string, unknown>[] = [];
				const client = this.createAdHocClient(sp);
				try {
					await client.connect(1500);
					const otherIsoDir = desktopAgentDirForSocket(sp, process.env);
					const otherIsoSessionDir = otherIsoDir ? desktopSessionDirForSocket(sp, process.env) : "";
					const savedCmd: Record<string, unknown> = {
						type: "list_saved_sessions",
						scope,
						cwd: explicitCwd || this.deps.getPrimaryCwd() || process.cwd(),
						...(otherIsoSessionDir ? { sessionDir: otherIsoSessionDir } : {}),
					};
					const [lRes, sRes] = await Promise.all([
						client.request({ type: "list" }, 3000).catch(() => undefined),
						client.request(savedCmd as never, 3000).catch(() => undefined),
					]);
					const activeRaw =
						lRes?.success && isRecord(lRes.data) && Array.isArray(lRes.data.sessions)
							? lRes.data.sessions.filter(isRecord)
							: [];
					const activeArr = otherIsoDir
						? filterSessionsForDesktopAgentDir(activeRaw, otherIsoDir, undefined, otherIsoSessionDir)
						: activeRaw;
					for (const s of activeArr) {
						activeOut.push({
							...s,
							id: s.id ?? s.sessionId,
							daemonSocket: sp,
							daemonLabel: label,
							isActive: true,
							canDelete: true,
						});
					}
					const savedRaw =
						sRes?.success && isRecord(sRes.data) && Array.isArray(sRes.data.sessions)
							? sRes.data.sessions.filter(isRecord)
							: [];
					const savedArr = otherIsoDir
						? filterSessionsForDesktopAgentDir(savedRaw, otherIsoDir, undefined, otherIsoSessionDir)
						: savedRaw;
					for (const s of savedArr) {
						const file =
							typeof s.path === "string" ? s.path : typeof s.sessionFile === "string" ? s.sessionFile : "";
						const { matched, entry } = this.activeMatchForFile(activeArr, file);
						const sid = typeof s.id === "string" ? s.id : undefined;
						const activeSid =
							entry && typeof entry.activeSessionId === "string" ? entry.activeSessionId : undefined;
						savedOut.push({
							...s,
							sessionFile: file,
							sessionPath: file,
							name: s.name ?? s.sessionName,
							daemonSocket: sp,
							daemonLabel: label,
							isActive:
								matched || (sid !== undefined && activeArr.some((a) => a.sessionId === sid || a.id === sid)),
							...(activeSid ? { activeSessionId: activeSid } : {}),
							canDelete: true,
						});
					}
				} catch (err) {
					errors.push({ socketPath: sp, error: err instanceof Error ? err.message : String(err) });
				} finally {
					try {
						client.close();
					} catch {
						/* ignore */
					}
				}
				return { isActiveDaemon, saved: savedOut, active: activeOut };
			}),
		);
		// Place active-daemon entries first so downstream deduplication prefers the active daemon.
		perDaemon.sort((a, b) => (a.isActiveDaemon === b.isActiveDaemon ? 0 : a.isActiveDaemon ? -1 : 1));
		const allSaved: Record<string, unknown>[] = [];
		const allActive: Record<string, unknown>[] = [];
		for (const item of perDaemon) {
			allSaved.push(...item.saved);
			allActive.push(...item.active);
		}
		return { sessions: allSaved, activeSessions: allActive, daemons: list.daemons, errors };
	}

	private async clientForTargetSocket(
		daemonSocketParam?: string,
	): Promise<{ client: BridgeDaemonClient; owned: boolean; socketPath: string }> {
		const currentSocket = this.deps.getSocketPath();
		if (!daemonSocketParam || normalizeSocketKey(daemonSocketParam) === normalizeSocketKey(currentSocket)) {
			await this.deps.ensureDaemon();
			const client = await this.deps.ensureClient();
			return { client, owned: false, socketPath: currentSocket };
		}
		const client = this.createAdHocClient(daemonSocketParam);
		try {
			await client.connect(3000);
		} catch (err) {
			try {
				client.close();
			} catch {
				/* ignore */
			}
			throw err;
		}
		return { client: client as unknown as BridgeDaemonClient, owned: true, socketPath: daemonSocketParam };
	}

	async sessionsListAnnotated(params: Record<string, unknown>): Promise<unknown> {
		const spParam =
			typeof params.daemonSocket === "string" && params.daemonSocket.trim() ? params.daemonSocket.trim() : undefined;
		const prefs = await readDesktopPrefs().catch(() => ({}) as DesktopPrefs);
		const scopePref = this.resolveSessionFilterScope(params, prefs);
		const { client, owned, socketPath } = await this.clientForTargetSocket(spParam);
		try {
			const activeRaw = await this.deps.listActiveSummaries(client);
			let isoDir = "";
			let isoSessionDir = "";
			if (spParam) {
				isoDir = desktopAgentDirForSocket(socketPath, process.env);
				isoSessionDir = isoDir ? desktopSessionDirForSocket(socketPath, process.env) : "";
			} else if (scopePref === "desktop_only") {
				isoDir = desktopAgentDirForSocket(socketPath, process.env) || resolveDesktopAgentDir(process.env);
				isoSessionDir = isoDir
					? desktopSessionDirForSocket(socketPath, process.env) || resolveIsolatedDesktopSessionDir(process.env)
					: "";
			} else if (scopePref === "active_daemon") {
				isoDir = desktopAgentDirForSocket(socketPath, process.env);
				isoSessionDir = isoDir ? desktopSessionDirForSocket(socketPath, process.env) : "";
			}
			const keep = this.buildDesktopKeepKeys();
			const active = isoDir ? filterSessionsForDesktopAgentDir(activeRaw, isoDir, keep, isoSessionDir) : activeRaw;
			const currentPrimarySid = this.deps.getPrimaryActiveSessionId();
			const targetSocket = socketPath;
			const labelTarget = this.clientLabel(targetSocket, prefs);
			return {
				...(currentPrimarySid ? { activeSessionId: currentPrimarySid } : {}),
				sessions: active.map((s) => {
					const isFailed = s.workerState === "failed" || s.statusLabel === "failed" || s.status === "failed";
					const isRecovering =
						!isFailed &&
						(s.workerState === "recovering" ||
							s.statusLabel === "recovering" ||
							s.status === "recovering" ||
							s.lifecycle === "recovering");
					const resolvedId = s.id ?? s.sessionId ?? s.activeSessionId;
					return {
						...s,
						id: resolvedId,
						...(s.activeSessionId !== undefined
							? {}
							: typeof resolvedId === "string" && resolvedId
								? { activeSessionId: resolvedId }
								: {}),
						sessionName: s.sessionName ?? s.name,
						name: s.sessionName ?? s.name,
						...(isRecovering
							? {
									status: typeof s.status === "string" && s.status ? s.status : "recovering",
									workerState:
										typeof s.workerState === "string" && s.workerState ? s.workerState : "recovering",
									statusLabel:
										typeof s.statusLabel === "string" && s.statusLabel ? s.statusLabel : "recovering",
									recovering: true,
								}
							: {}),
						isActive: true,
						canDelete: true,
						daemonSocket: targetSocket,
						daemonLabel: labelTarget,
					};
				}),
			};
		} finally {
			if (owned) client.close();
		}
	}

	private activeMatchForFile(
		active: Array<Record<string, unknown>>,
		filePath: string,
	): { matched: boolean; entry: Record<string, unknown> | undefined } {
		if (!filePath) return { matched: false, entry: undefined };
		const target = canonicalFile(filePath);
		const found = active.find((s) => {
			const f = s.sessionFile ?? s.path ?? s.sessionPath;
			return typeof f === "string" && canonicalFile(f) === target;
		});
		return { matched: Boolean(found), entry: found };
	}

	private async sessionsSavedForSocket(
		spParam: string | undefined,
		params: Record<string, unknown>,
		prefs: DesktopPrefs,
		options: { forceDesktopFilter: boolean; includeDaemons: boolean },
	): Promise<{ sessions: Record<string, unknown>[]; daemons?: unknown[] }> {
		const { client, owned, socketPath } = await this.clientForTargetSocket(spParam);
		try {
			const label = this.clientLabel(socketPath, prefs);
			const primarySid = this.deps.getPrimaryActiveSessionId();
			const scope = typeof params.scope === "string" && params.scope.trim() ? params.scope.trim() : "all";
			const explicitCwd = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : undefined;
			const explicitSessionDir =
				typeof params.sessionDir === "string" && params.sessionDir.trim() ? params.sessionDir.trim() : undefined;
			const isoDir = options.forceDesktopFilter
				? desktopAgentDirForSocket(socketPath, process.env) || resolveDesktopAgentDir(process.env)
				: desktopAgentDirForSocket(socketPath, process.env);
			const isoSessionDir = isoDir
				? desktopSessionDirForSocket(socketPath, process.env) || resolveIsolatedDesktopSessionDir(process.env)
				: "";
			const targetSessionDir = explicitSessionDir || isoSessionDir || undefined;
			const cmd: Record<string, unknown> = {
				type: "list_saved_sessions",
				scope,
			};
			// Never send activeSessionId alongside sessionDir or explicit cwd: daemon-supervisor
			// prefers activeSessionId over sessionDir and fails if primarySid has exited.
			if (!spParam && !targetSessionDir && !explicitCwd && primarySid) {
				cmd.activeSessionId = primarySid;
			} else {
				cmd.cwd = explicitCwd || this.deps.getPrimaryCwd() || process.cwd();
				if (targetSessionDir) cmd.sessionDir = targetSessionDir;
			}
			const res = await client.request(cmd as { type: string }, 25_000);
			if (!res.success) throw new BridgeError("daemon_error", res.error ?? "list_saved_sessions failed");
			const list: unknown[] = isRecord(res.data) && Array.isArray(res.data.sessions) ? res.data.sessions : [];
			const active = await this.deps.listActiveSummaries(client).catch(() => [] as Record<string, unknown>[]);
			const keep = this.buildDesktopKeepKeys();
			const keptList = isoDir
				? filterSessionsForDesktopAgentDir(list.filter(isRecord), isoDir, keep, isoSessionDir)
				: list.filter(isRecord);
			const annotated = keptList.map((item) => {
				const file =
					typeof item.path === "string" ? item.path : typeof item.sessionFile === "string" ? item.sessionFile : "";
				const { matched, entry } = this.activeMatchForFile(active, file);
				const sid = typeof item.id === "string" ? item.id : undefined;
				const fallbackEntry =
					!entry && sid !== undefined ? active.find((s) => s.sessionId === sid || s.id === sid) : undefined;
				const activeEntry = entry ?? fallbackEntry;
				const activeSid =
					activeEntry && typeof activeEntry.activeSessionId === "string" ? activeEntry.activeSessionId : undefined;
				const isFailed = Boolean(
					activeEntry &&
						(activeEntry.workerState === "failed" ||
							activeEntry.statusLabel === "failed" ||
							activeEntry.status === "failed"),
				);
				const isRecovering = Boolean(
					activeEntry &&
						!isFailed &&
						(activeEntry.workerState === "recovering" ||
							activeEntry.statusLabel === "recovering" ||
							activeEntry.status === "recovering" ||
							activeEntry.lifecycle === "recovering"),
				);
				return {
					...item,
					sessionFile: file,
					sessionPath: file,
					name: item.name ?? item.sessionName,
					daemonSocket: socketPath,
					daemonLabel: label,
					isActive: matched || Boolean(fallbackEntry),
					...(activeSid ? { activeSessionId: activeSid } : {}),
					...(activeEntry?.workerState ? { workerState: activeEntry.workerState } : {}),
					...(activeEntry?.statusLabel ? { statusLabel: activeEntry.statusLabel } : {}),
					...(isRecovering
						? {
								status:
									typeof activeEntry?.status === "string" && activeEntry.status
										? activeEntry.status
										: "recovering",
								recovering: true,
							}
						: {}),
					canDelete: true,
				};
			});
			if (options.includeDaemons) {
				const daemonsRes = (await this.daemonsList({}).catch(() => ({ daemons: [] }))) as { daemons: unknown[] };
				return { sessions: annotated, daemons: daemonsRes.daemons };
			}
			return { sessions: annotated };
		} finally {
			if (owned) client.close();
		}
	}

	async sessionsSavedAnnotated(params: Record<string, unknown>): Promise<unknown> {
		const spParam =
			typeof params.daemonSocket === "string" && params.daemonSocket.trim() ? params.daemonSocket.trim() : undefined;
		const prefs = await readDesktopPrefs().catch(() => ({}) as DesktopPrefs);
		const scopePref = this.resolveSessionFilterScope(params, prefs);
		if (!spParam && scopePref === "all_daemons") {
			const conn = await this.daemonsConnections(params);
			const deduped: Record<string, unknown>[] = [];
			const seen = new Set<string>();
			for (const item of conn.sessions) {
				const file =
					typeof item.sessionFile === "string" ? item.sessionFile : typeof item.path === "string" ? item.path : "";
				const dedupKey = file
					? `file:${canonicalFile(file)}`
					: `id:${String(item.daemonSocket ?? "")}:${String(item.id ?? item.sessionId ?? "")}`;
				if (seen.has(dedupKey)) continue;
				seen.add(dedupKey);
				deduped.push(item);
			}
			return { sessions: deduped, daemons: conn.daemons };
		}
		return this.sessionsSavedForSocket(spParam, params, prefs, {
			forceDesktopFilter: !spParam && scopePref === "desktop_only",
			includeDaemons: params.includeDaemons === true,
		});
	}

	async sessionDeleteSaved(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const sessionPath = requireString(params.sessionPath, "sessionPath");
		if (!existsSync(sessionPath)) {
			throw new BridgeError("session_not_found", `Session file does not exist: ${sessionPath}`);
		}
		const sessionId = typeof params.sessionId === "string" ? params.sessionId : undefined;
		const daemonSocketParam =
			typeof params.daemonSocket === "string" && params.daemonSocket.trim() ? params.daemonSocket.trim() : undefined;
		const { client, owned, socketPath } = await this.clientForTargetSocket(daemonSocketParam);
		try {
			const label = this.clientLabel(socketPath, await readDesktopPrefs().catch(() => ({}) as DesktopPrefs));
			let activeSummary: Record<string, unknown> | undefined;
			try {
				const active = await this.deps.listActiveSummaries(client);
				activeSummary = this.activeMatchForFile(active, sessionPath).entry;
			} catch {
				// ignore list failure
			}

			// Detach bridge-side views for this session first (never killing daemon).
			const targetCanon = canonicalFile(sessionPath);
			const idsToClose: Array<string | undefined> = [sessionId];
			const toDetach: Array<{
				key: string;
				sessionFile?: string;
				activeSessionId?: string;
				sessionId?: string;
				connection: { dispose(): Promise<void> };
			}> = [];
			for (const e of this.deps.entriesSnapshot()) {
				if (
					(e.sessionFile && canonicalFile(e.sessionFile) === targetCanon) ||
					(sessionId && (e.activeSessionId === sessionId || e.sessionId === sessionId || e.key === sessionId))
				) {
					toDetach.push(e);
					idsToClose.push(e.activeSessionId, e.sessionId, e.key);
				}
			}
			for (const e of toDetach) {
				this.deps.detachEntryForDeletion(e);
			}
			this.deps.watchersCloseForSession(...idsToClose);
			this.deps.clearPrimaryIf(idsToClose);

			// If session is active in daemon, close only that session worker (daemon process stays alive).
			const targetActiveId =
				activeSummary && typeof activeSummary.activeSessionId === "string"
					? activeSummary.activeSessionId
					: undefined;
			if (targetActiveId) {
				try {
					await client.request({ type: "kill", activeSessionId: targetActiveId } as { type: string }, 15_000);
				} catch (err) {
					throw new BridgeError(
						"session_active_delete_failed",
						`Could not stop active session before deletion: ${err instanceof Error ? err.message : String(err)}`,
					);
				}
			}

			const res = await client.request({ type: "delete_saved_session", sessionPath } as { type: string }, 30_000);
			if (!res.success) {
				throw new BridgeError("daemon_error", res.error ?? "delete_saved_session failed");
			}
			const data = isRecord(res.data) ? res.data : {};
			if (data.ok === false) {
				throw new BridgeError(
					"delete_failed",
					typeof data.error === "string" ? data.error : "delete_saved_session failed",
				);
			}

			this.deps.push("sessions.changed", {
				reason: "delete_saved",
				sessionPath,
				daemonSocket: socketPath,
				daemonLabel: label,
			});
			this.deps.push("roster.update", { changed: [] });
			return { deleted: true, sessionPath, daemonSocket: socketPath, daemonLabel: label, result: data };
		} finally {
			if (owned) client.close();
		}
	}

	private expandUserPath(rawPath: string): string {
		const trimmed = rawPath.trim();
		if (trimmed === "~") return homedir();
		if (trimmed.startsWith("~/") || trimmed.startsWith("~\\")) {
			return join(homedir(), trimmed.slice(2));
		}
		return trimmed;
	}

	private isUnsupportedSessionBundleError(message: string | undefined): boolean {
		if (!message) return false;
		return /unknown command|unsupported|does not support|session_bundle/i.test(message);
	}

	async sessionExport(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const sessionPath = resolve(this.expandUserPath(requireString(params.sessionPath, "sessionPath")));
		const rawOutputParam =
			typeof params.outputPath === "string" && params.outputPath.trim()
				? resolve(this.expandUserPath(params.outputPath))
				: "";
		const formatRaw = typeof params.format === "string" ? params.format.toLowerCase().trim() : "";
		const format: "html" | "jsonl" | "bundle" =
			formatRaw === "bundle" ||
			formatRaw === "prime-session" ||
			formatRaw === SESSION_BUNDLE_EXTENSION ||
			(!formatRaw && rawOutputParam.toLowerCase().endsWith(SESSION_BUNDLE_EXTENSION))
				? "bundle"
				: formatRaw === "jsonl"
					? "jsonl"
					: "html";
		if (!existsSync(sessionPath)) {
			throw new BridgeError("session_not_found", `Session file does not exist: ${sessionPath}`);
		}
		let outputPath = rawOutputParam;
		if (!outputPath) {
			const base = basename(sessionPath).replace(/\.jsonl$/i, "");
			const ext = format === "bundle" ? SESSION_BUNDLE_EXTENSION : `.${format}`;
			outputPath = join(
				process.env.TEMP || process.env.TMPDIR || tmpdir() || dirname(sessionPath),
				`${base}-export-${Date.now()}${ext}`,
			);
		}
		await fsp.mkdir(dirname(outputPath), { recursive: true });

		const daemonSocketParam =
			typeof params.daemonSocket === "string" && params.daemonSocket.trim() ? params.daemonSocket.trim() : undefined;

		if (format === "bundle") {
			const includeKernelState = params.includeKernelState === true;
			const includeSubagents = params.includeSubagents !== false;
			let bundleResult: ExportSessionBundleResult | undefined;
			try {
				const { client, owned } = await this.clientForTargetSocket(daemonSocketParam);
				try {
					const supportsBundle = client.supportsServerCapability?.("session_bundle");
					if (supportsBundle !== false) {
						const res = await client.request(
							{
								type: "export_session_bundle",
								sessionPath,
								outputPath,
								includeKernelState,
								includeSubagents,
							} as { type: string },
							120_000,
						);
						if (res.success && isRecord(res.data) && typeof res.data.outputPath === "string") {
							bundleResult = res.data as unknown as ExportSessionBundleResult;
							outputPath = resolve(bundleResult.outputPath);
						} else if (
							!res.success &&
							supportsBundle === true &&
							!this.isUnsupportedSessionBundleError(res.error)
						) {
							throw new BridgeError("export_failed", res.error ?? "export_session_bundle failed");
						}
					}
				} finally {
					if (owned) client.close();
				}
			} catch (err) {
				if (err instanceof BridgeError) throw err;
				// Offline / legacy daemon fallback below.
			}

			if (!bundleResult) {
				try {
					bundleResult = await exportSessionBundle({
						sessionPath,
						outputPath,
						includeKernelState,
						includeSubagents,
					});
					outputPath = resolve(bundleResult.outputPath);
				} catch (err) {
					throw new BridgeError("export_failed", err instanceof Error ? err.message : String(err));
				}
			}

			if (!existsSync(outputPath)) {
				throw new BridgeError("export_failed", `Export reported success but file does not exist: ${outputPath}`);
			}
			const st = await fsp.stat(outputPath);
			return {
				ok: true,
				outputPath,
				format: "bundle",
				size: st.size,
				rootSessionId: bundleResult.rootSessionId,
				...(bundleResult.sessionName ? { sessionName: bundleResult.sessionName } : {}),
				fileCount: bundleResult.fileCount,
				totalBytes: bundleResult.totalBytes,
				subagentCount: bundleResult.subagentCount,
				includesKernelState: bundleResult.includesKernelState,
				warnings: Array.isArray(bundleResult.warnings) ? bundleResult.warnings : [],
			};
		}

		let exportedViaDaemon = false;
		try {
			const { client, owned } = await this.clientForTargetSocket(daemonSocketParam);
			try {
				const active = await this.deps.listActiveSummaries(client);
				const { matched, entry } = this.activeMatchForFile(active, sessionPath);
				const activeSessionId =
					matched && entry && typeof entry.activeSessionId === "string" ? entry.activeSessionId : undefined;
				if (activeSessionId) {
					const res = await client.request(
						{
							type: format === "html" ? "export_html" : "export_jsonl",
							activeSessionId,
							outputPath,
						} as { type: string },
						60_000,
					);
					if (
						res.success &&
						isRecord(res.data) &&
						typeof res.data.path === "string" &&
						existsSync(res.data.path)
					) {
						outputPath = resolve(res.data.path);
						exportedViaDaemon = true;
					}
				}
			} finally {
				if (owned) client.close();
			}
		} catch {
			// Offline fallback below.
		}

		if (!exportedViaDaemon) {
			if (format === "html") {
				const out = await exportFromFile(sessionPath, { outputPath });
				outputPath = resolve(out);
			} else {
				const fileEntries = await loadEntriesFromFileAsync(sessionPath);
				const header = fileEntries.find((e) => e.type === "session") as unknown as
					| Record<string, unknown>
					| undefined;
				if (!header) throw new BridgeError("invalid_session", `No session header found in ${sessionPath}`);
				const byId = new Map<string, Record<string, unknown>>();
				let leaf: Record<string, unknown> | undefined;
				for (const e of fileEntries) {
					if (e.type === "session") continue;
					const rec = e as unknown as Record<string, unknown>;
					if (typeof rec.id === "string") {
						byId.set(rec.id, rec);
						leaf = rec;
					}
				}
				const branch: Record<string, unknown>[] = [];
				let cur: Record<string, unknown> | undefined = leaf;
				const seen = new Set<string>();
				while (cur && typeof cur.id === "string" && !seen.has(cur.id)) {
					seen.add(cur.id);
					branch.push(cur);
					cur = typeof cur.parentId === "string" ? byId.get(cur.parentId) : undefined;
				}
				branch.reverse();
				const outHeader: Record<string, unknown> = {
					type: "session",
					version: typeof header.version === "number" ? header.version : 3,
					id: typeof header.id === "string" ? header.id : `export-${Date.now()}`,
					timestamp: new Date().toISOString(),
					cwd: typeof header.cwd === "string" ? header.cwd : process.cwd(),
				};
				if (typeof header.parentSession === "string") outHeader.parentSession = header.parentSession;
				const lines = [JSON.stringify(outHeader)];
				let prevId: string | null = null;
				for (const entry of branch) {
					const linear = { ...entry, parentId: prevId };
					lines.push(JSON.stringify(linear));
					prevId = entry.id as string;
				}
				await fsp.writeFile(outputPath, `${lines.join("\n")}\n`, "utf8");
			}
		}

		if (!existsSync(outputPath)) {
			throw new BridgeError("export_failed", `Export reported success but file does not exist: ${outputPath}`);
		}
		const st = await fsp.stat(outputPath);
		return { ok: true, outputPath, format, size: st.size };
	}

	async sessionImport(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const inputPath = resolve(this.expandUserPath(requireString(params.inputPath, "inputPath")));
		if (!existsSync(inputPath)) {
			throw new BridgeError("file_not_found", `Import file does not exist: ${inputPath}`);
		}
		const cwdOverride =
			typeof params.cwdOverride === "string" && params.cwdOverride.trim()
				? resolve(this.expandUserPath(params.cwdOverride))
				: undefined;
		const nameOverride =
			typeof params.nameOverride === "string" && params.nameOverride.trim() ? params.nameOverride.trim() : undefined;
		const idPolicy: "remap" | "preserve" = params.idPolicy === "preserve" ? "preserve" : "remap";
		const includeKernelState = params.includeKernelState === true;
		const daemonSocketParam =
			typeof params.daemonSocket === "string" && params.daemonSocket.trim() ? params.daemonSocket.trim() : undefined;
		const prefs = await readDesktopPrefs().catch(() => ({}) as DesktopPrefs);
		const targetSocket = daemonSocketParam || this.deps.getSocketPath();
		const label = this.clientLabel(targetSocket, prefs);
		const isolatedAgentDir = desktopAgentDirForSocket(targetSocket);
		const isolatedSessionDir = desktopSessionDirForSocket(targetSocket);

		let importResult: ImportSessionBundleResult | undefined;
		try {
			const { client, owned } = await this.clientForTargetSocket(daemonSocketParam);
			try {
				const supportsBundle = client.supportsServerCapability?.("session_bundle");
				if (supportsBundle !== false) {
					const res = await client.request(
						{
							type: "import_session_bundle",
							inputPath,
							...(isolatedSessionDir ? { sessionDir: isolatedSessionDir } : {}),
							...(cwdOverride ? { cwdOverride } : {}),
							...(nameOverride ? { nameOverride } : {}),
							idPolicy,
							includeKernelState,
						} as { type: string },
						120_000,
					);
					if (res.success && isRecord(res.data) && typeof res.data.sessionPath === "string") {
						importResult = res.data as unknown as ImportSessionBundleResult;
					} else if (!res.success && supportsBundle === true && !this.isUnsupportedSessionBundleError(res.error)) {
						throw new BridgeError("import_failed", res.error ?? "import_session_bundle failed");
					}
				}
			} finally {
				if (owned) client.close();
			}
		} catch (err) {
			if (err instanceof BridgeError) throw err;
			// Offline / legacy daemon fallback below.
		}

		if (!importResult) {
			try {
				importResult = await importSessionBundle({
					inputPath,
					agentDir: isolatedAgentDir || getAgentDir(),
					...(isolatedSessionDir ? { sessionDir: isolatedSessionDir } : {}),
					...(cwdOverride ? { cwdOverride } : {}),
					...(nameOverride ? { nameOverride } : {}),
					idPolicy,
					includeKernelState,
				});
			} catch (err) {
				throw new BridgeError("import_failed", err instanceof Error ? err.message : String(err));
			}
		}

		const sessionPath = resolve(importResult.sessionPath);
		this.deps.push("sessions.changed", {
			reason: "import",
			sessionId: importResult.sessionId,
			sessionPath,
			daemonSocket: targetSocket,
			daemonLabel: label,
		});
		this.deps.push("roster.update", { changed: [] });
		return {
			ok: true,
			sessionId: importResult.sessionId,
			sessionPath,
			cwd: importResult.cwd,
			...(importResult.sessionName ? { sessionName: importResult.sessionName } : {}),
			subagentCount: importResult.subagentCount,
			restoredKernelState: importResult.restoredKernelState,
			warnings: Array.isArray(importResult.warnings) ? importResult.warnings : [],
			daemonSocket: targetSocket,
			daemonLabel: label,
		};
	}

	async sessionStatsDetail(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const sessionPath = resolve(requireString(params.sessionPath, "sessionPath"));
		const sessionId = typeof params.sessionId === "string" ? params.sessionId : undefined;
		const daemonSocketParam =
			typeof params.daemonSocket === "string" && params.daemonSocket.trim() ? params.daemonSocket.trim() : undefined;
		const prefs = await readDesktopPrefs().catch(() => ({}) as DesktopPrefs);
		const daemonSocket = daemonSocketParam || this.deps.getSocketPath();
		const daemonLabel = this.clientLabel(daemonSocket, prefs);

		if (!existsSync(sessionPath)) {
			throw new BridgeError("session_not_found", `Session file does not exist: ${sessionPath}`);
		}
		const st = await fsp.stat(sessionPath);
		const fileEntries = await loadEntriesFromFileAsync(sessionPath);
		const header = fileEntries.find((e) => e.type === "session") as unknown as Record<string, unknown> | undefined;
		const entries = fileEntries.filter((e) => e.type !== "session") as unknown as Record<string, unknown>[];

		let sessionName: string | undefined;
		let model: string | undefined;
		let thinkingLevel: string | undefined;
		let availableThinkingLevels: string[] | undefined;
		let userMessages = 0;
		let assistantMessages = 0;
		let messageCount = 0;
		let toolCalls = 0;
		let inputTokens = 0;
		let outputTokens = 0;
		let cacheRead = 0;
		let cacheWrite = 0;
		let cost = 0;
		const firstTimestamp: string | undefined = typeof header?.timestamp === "string" ? header.timestamp : undefined;
		let lastTimestamp: string | undefined;

		for (const entry of entries) {
			if (entry.type === "session_info" && typeof entry.name === "string" && entry.name.trim()) {
				sessionName = entry.name;
			} else if (entry.type === "model_change") {
				const mid = typeof entry.modelId === "string" ? entry.modelId : undefined;
				const prov = typeof entry.provider === "string" ? entry.provider : undefined;
				if (mid) model = prov ? `${prov}/${mid}` : mid;
			} else if (entry.type === "thinking_level_change" && typeof entry.thinkingLevel === "string") {
				thinkingLevel = entry.thinkingLevel;
			}
			if (typeof entry.timestamp === "string") lastTimestamp = entry.timestamp;
			if (entry.type !== "message" || !isRecord(entry.message)) continue;
			const msg = entry.message;
			const role = msg.role;
			if (role === "user") {
				userMessages++;
				messageCount++;
			} else if (role === "assistant") {
				assistantMessages++;
				messageCount++;
				if (typeof msg.model === "string" && msg.model) {
					model = typeof msg.provider === "string" && msg.provider ? `${msg.provider}/${msg.model}` : msg.model;
				}
				if (isRecord(msg.usage)) {
					inputTokens += typeof msg.usage.input === "number" ? msg.usage.input : 0;
					outputTokens += typeof msg.usage.output === "number" ? msg.usage.output : 0;
					cacheRead += typeof msg.usage.cacheRead === "number" ? msg.usage.cacheRead : 0;
					cacheWrite += typeof msg.usage.cacheWrite === "number" ? msg.usage.cacheWrite : 0;
					if (isRecord(msg.usage.cost) && typeof msg.usage.cost.total === "number") cost += msg.usage.cost.total;
				}
			}
			if (Array.isArray(msg.content)) {
				for (const block of msg.content) {
					if (isRecord(block) && block.type === "toolCall") toolCalls++;
				}
			}
		}
		const totalTokens = inputTokens + outputTokens + cacheRead + cacheWrite;

		let isActive = false;
		let activeSessionId: string | undefined = sessionId;
		let isStreaming = false;
		let daemonStats: Record<string, unknown> | undefined;
		try {
			const { client, owned } = await this.clientForTargetSocket(daemonSocketParam);
			try {
				const active = await this.deps.listActiveSummaries(client);
				const { matched, entry } = this.activeMatchForFile(active, sessionPath);
				if (matched && entry) {
					isActive = true;
					activeSessionId = typeof entry.activeSessionId === "string" ? entry.activeSessionId : activeSessionId;
					isStreaming = Boolean(entry.isStreaming ?? entry.activity === "streaming");
					if (activeSessionId) {
						const gsRes = await client
							.request({ type: "get_connection_state", activeSessionId } as { type: string }, 4000)
							.catch(() => undefined);
						if (gsRes?.success && isRecord(gsRes.data)) {
							const ds = gsRes.data;
							isStreaming = Boolean(ds.isStreaming ?? isStreaming);
							if (typeof ds.thinkingLevel === "string") thinkingLevel = ds.thinkingLevel;
							if (Array.isArray(ds.availableThinkingLevels)) {
								const parsed = ds.availableThinkingLevels.filter((v): v is string => typeof v === "string");
								if (parsed.length > 0) availableThinkingLevels = parsed;
							}
							if (isRecord(ds.model) && typeof ds.model.id === "string") {
								const mId = ds.model.id;
								const mProv = typeof ds.model.provider === "string" ? ds.model.provider : "";
								model = mProv ? `${mProv}/${mId}` : mId;
							} else if (typeof ds.model === "string") {
								model = ds.model;
							}
						}
						const statsRes = await client
							.request({ type: "get_session_stats", activeSessionId } as { type: string }, 4000)
							.catch(() => undefined);
						if (statsRes?.success && isRecord(statsRes.data)) {
							daemonStats = statsRes.data;
							if (isRecord(daemonStats.tokens)) {
								inputTokens =
									typeof daemonStats.tokens.input === "number" ? daemonStats.tokens.input : inputTokens;
								outputTokens =
									typeof daemonStats.tokens.output === "number" ? daemonStats.tokens.output : outputTokens;
								cacheRead =
									typeof daemonStats.tokens.cacheRead === "number" ? daemonStats.tokens.cacheRead : cacheRead;
								cacheWrite =
									typeof daemonStats.tokens.cacheWrite === "number"
										? daemonStats.tokens.cacheWrite
										: cacheWrite;
							}
							if (typeof daemonStats.cost === "number") cost = daemonStats.cost;
							if (typeof daemonStats.userMessages === "number") userMessages = daemonStats.userMessages;
							if (typeof daemonStats.assistantMessages === "number")
								assistantMessages = daemonStats.assistantMessages;
							if (typeof daemonStats.toolCalls === "number") toolCalls = daemonStats.toolCalls;
							if (typeof daemonStats.totalMessages === "number") messageCount = daemonStats.totalMessages;
						}
					}
				}
			} finally {
				if (owned) client.close();
			}
		} catch {
			// Offline-only stats fallback.
		}

		const parentSessionPath =
			header && typeof header.parentSession === "string"
				? header.parentSession
				: header && typeof header.parentSessionPath === "string"
					? header.parentSessionPath
					: null;
		const statCreated = st.birthtimeMs > 0 ? st.birthtime.toISOString() : st.mtime.toISOString();
		const created = firstTimestamp ?? statCreated;
		const modified = st.mtime.toISOString();
		const headerCwd = header && typeof header.cwd === "string" ? header.cwd : "";
		const daemonTokenTotal =
			daemonStats && isRecord(daemonStats.tokens) && typeof daemonStats.tokens.total === "number"
				? daemonStats.tokens.total
				: inputTokens + outputTokens + cacheRead + cacheWrite;

		return {
			sessionFile: sessionPath,
			sessionPath,
			sessionName: sessionName ?? null,
			cwd: headerCwd,
			created,
			modified,
			lastTimestamp: lastTimestamp ?? modified,
			messageCount,
			userMessages,
			assistantMessages,
			toolCalls,
			cost: Math.round(cost * 1e10) / 1e10,
			tokens: {
				input: inputTokens,
				output: outputTokens,
				cacheRead,
				cacheWrite,
				total: daemonTokenTotal,
			},
			model: model ?? null,
			thinkingLevel: thinkingLevel ?? null,
			...(availableThinkingLevels ? { availableThinkingLevels } : {}),
			parentSessionPath,
			isActive,
			isStreaming,
			daemonSocket,
			daemonLabel,
			...(totalTokens !== daemonTokenTotal ? { parsedTokensTotal: totalTokens } : {}),
		};
	}

	async settingsGet(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const scope = params.scope === "project" ? "project" : "global";
		const cwdParam = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : undefined;
		const resolvedCwd = cwdParam ? resolve(cwdParam) : this.deps.getPrimaryCwd();
		const agentDir = resolveDesktopAgentDir();
		const filePath =
			scope === "project" ? join(resolvedCwd, ".prime", "settings.json") : join(agentDir, "settings.json");

		const { SettingsManager } = await import("../../coding-agent/src/core/settings-manager.js");
		let settings: Record<string, unknown> = {};
		try {
			const sm = SettingsManager.create(resolvedCwd, agentDir);
			settings = structuredClone(
				scope === "project" ? sm.getProjectSettings() : sm.getGlobalSettings(),
			) as unknown as Record<string, unknown>;
		} catch {
			settings = await readJsonRecord(filePath);
		}
		const rawFile = await readJsonRecord(filePath);
		const merged = { ...settings, ...rawFile };

		const daemonInfo: Record<string, unknown> = { socket: this.deps.getSocketPath() };
		try {
			const client = await shortTimeout(this.deps.ensureClient(), 5000, "ensureClient");
			const sid = this.deps.getPrimaryActiveSessionId();
			if (sid) {
				const stRes = await client
					.request({ type: "get_connection_state", activeSessionId: sid } as { type: string }, 4000)
					.catch(() => undefined);
				if (stRes?.success && isRecord(stRes.data)) {
					daemonInfo.thinkingLevel = stRes.data.thinkingLevel;
					if (stRes.data.availableThinkingLevels !== undefined) {
						daemonInfo.availableThinkingLevels = stRes.data.availableThinkingLevels;
					}
					daemonInfo.steeringMode = stRes.data.steeringMode;
					daemonInfo.followUpMode = stRes.data.followUpMode;
					daemonInfo.autoCompactionEnabled = stRes.data.autoCompactionEnabled;
					if (typeof stRes.data.retryEnabled === "boolean") daemonInfo.retryEnabled = stRes.data.retryEnabled;
				}
			}
		} catch {
			// daemon fields optional when disconnected
		}
		if (daemonInfo.retryEnabled === undefined) {
			daemonInfo.retryEnabled = isRecord(merged.retry) ? merged.retry.enabled : undefined;
		}
		return { settings: merged, path: filePath, scope, daemon: daemonInfo };
	}

	async settingsSet(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const key = requireString(params.key, "key");
		const value = params.value;
		const scope = params.scope === "project" ? "project" : "global";
		const cwdParam = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : undefined;
		const resolvedCwd = cwdParam ? resolve(cwdParam) : this.deps.getPrimaryCwd();
		const filePath =
			scope === "project"
				? join(resolvedCwd, ".prime", "settings.json")
				: join(resolveDesktopAgentDir(), "settings.json");

		const effectiveKey = key === "retryEnabled" ? "retry.enabled" : key;
		await withSettingsWriteLock(async () => {
			const current = await readJsonRecord(filePath);
			if (existsSync(filePath)) {
				const bakPath = `${filePath}.bak-gui`;
				if (!existsSync(bakPath)) {
					try {
						await fsp.copyFile(filePath, bakPath);
					} catch {
						/* ignore backup failure */
					}
				}
			}
			setByDotPathSafe(current, effectiveKey, value);
			await writeJsonAtomic(filePath, current);
		});

		const runtimeApplied: string[] = [];
		const appliedErrors: string[] = [];
		try {
			const client = await shortTimeout(this.deps.ensureClient(), 4000, "ensureClient");
			const sid = this.deps.getPrimaryActiveSessionId();
			if (sid) {
				const sendCmd = async (type: string, extra: Record<string, unknown>) => {
					const r = await client.request({ type, activeSessionId: sid, ...extra } as { type: string }, 10_000);
					if (!r.success) throw new Error(r.error ?? `${type} failed`);
					runtimeApplied.push(type);
				};
				const applyOne = async (k: string, v: unknown) => {
					try {
						if (k === "steeringMode" && (v === "all" || v === "one-at-a-time")) {
							await sendCmd("set_steering_mode", { mode: v });
						} else if (k === "followUpMode" && (v === "all" || v === "one-at-a-time")) {
							await sendCmd("set_follow_up_mode", { mode: v });
						} else if (
							(k === "compaction.enabled" || k === "compactionEnabled" || k === "autoCompactionEnabled") &&
							typeof v === "boolean"
						) {
							await sendCmd("set_auto_compaction", { enabled: v });
						} else if ((k === "retry.enabled" || k === "retryEnabled") && typeof v === "boolean") {
							await sendCmd("set_auto_retry", { enabled: v });
						}
					} catch (err) {
						appliedErrors.push(`${k}: ${err instanceof Error ? err.message : String(err)}`);
					}
				};
				await applyOne(effectiveKey, value);
			}
		} catch (err) {
			appliedErrors.push(err instanceof Error ? err.message : String(err));
		}

		return {
			saved: true,
			key,
			value,
			scope,
			path: filePath,
			runtimeApplied,
			...(appliedErrors.length ? { runtimeErrors: appliedErrors } : {}),
		};
	}
}
