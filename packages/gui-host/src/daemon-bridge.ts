import { inflateSync } from "node:zlib";
import { closeSync, existsSync, openSync, readSync } from "node:fs";
import { join as joinPath } from "node:path";
import { dirname, resolve as resolvePath } from "node:path";
import { fileURLToPath } from "node:url";
import type { ThinkingLevel } from "@earendil-works/pi-agent-core";
import type { ImageContent } from "@earendil-works/pi-ai";
import {
	collectDaemonClientEnv,
	collectDaemonLaunchEnv,
} from "../../coding-agent/src/modes/daemon/daemon-protocol.js";
import type { SessionSummary } from "../../coding-agent/src/modes/daemon/daemon-session-list.js";
import { DaemonClient } from "../../coding-agent/src/modes/daemon/daemon-client.js";
import { defaultDaemonSocketPath } from "../../coding-agent/src/modes/daemon/daemon-socket.js";
import { ensureInteractiveDaemonRunning } from "../../coding-agent/src/cli/daemon-launch.js";
import { DaemonAgentConnection } from "../../coding-agent/src/modes/agent-connection/daemon-agent-connection.js";
import type {
	AgentConnectionEvent,
	AgentConnectionExtensionUiResponse,
	AgentConnectionSnapshot,
	AgentConnectionState,
	AgentConnectionModel,
} from "../../coding-agent/src/modes/agent-connection/types.js";
import {
	ensurePrivateSocketDir,
	isDesktopDaemonMode,
	normalizeSocketKey,
	resolveBundledCliEntry,
	resolveDesktopAgentDir,
	resolveDesktopSessionDir,
	validateUnixSocketPathLength,
} from "./desktop-paths.js";
import {
	daemonEnvForSocket,
	desktopAgentDirForSocket,
	prepareDesktopAgentHome,
	resolveDesktopSessionDir as resolveIsolatedDesktopSessionDir,
	resolveRealPathWithFallback,
} from "./daemon-isolation.js";
import {
	listProviders,
	upsertProvider,
	deleteProvider,
	upsertModels,
	deleteModel,
	fetchRemoteModels,
	readDesktopSettingsFromDisk,
	readJsonRecord,
	setByDotPathSafe,
	withSettingsWriteLock,
	writeJsonAtomic,
} from "./settings-store.js";
import { SessionManager } from "../../coding-agent/src/core/session-manager.js";
import { HubRpcManager } from "./session-daemon-hub.js";
import { findExactModelReferenceMatch } from "../../coding-agent/src/core/model-resolver.js";
import {
	BUILTIN_SLASH_COMMANDS,
	parseRefineCommandOptions,
	resolveBuiltinSlashCommandName,
} from "../../coding-agent/src/core/slash-commands.js";
import {
	BridgeError,
	type ExtensionUiResponseParams,
	type InspectAssignParams,
	type InspectDeleteParams,
	type InspectEvalParams,
	type InspectListParams,
	isRecord,
	type PythonExecParams,
	type PythonExecResult,
	requireString,
	type RpcEvent,
	type RpcEventSink,
} from "./protocol.js";
import {
	buildInspectDetailCode,
	INSPECT_TRANSPORT_MIME, buildInspectListCode,
	buildInspectVarDetailCode,
	DirectReplKernel,
} from "./kernel-runner.js";

/** Structural subset of DaemonClient used by the bridge (allows mock injection). */
export interface BridgeDaemonClient {
	readonly isConnected: boolean;
	connect(timeoutMs?: number): Promise<void>;
	close(): void;
	request(command: Record<string, unknown> & { type: string }, timeoutMs?: number): Promise<{ success: boolean; data?: unknown; error?: string }>;
	waitForHello(timeoutMs?: number): Promise<unknown>;
	supportsWorkerToken?(): boolean;
	onClose(listener: (error: Error) => void): () => void;
	onMessage?(listener: (message: unknown) => void): () => void;
	enableAutoReconnect?(options: {
		recoverDaemon: () => Promise<void>;
		timeoutMs?: number;
		onStatus?: (status: { status: "reconnecting" | "connected" | "failed"; error?: string }) => void;
	}): void;
}

/** Structural subset of DaemonAgentConnection used by the bridge. */
export interface BridgeSessionConnection {
	subscribe(listener: (event: AgentConnectionEvent) => void | Promise<void>): () => void;
	getState(): Promise<AgentConnectionState>;
	getInitialSnapshot(): Promise<AgentConnectionSnapshot>;
	flushBufferedSessionEvents?(): Promise<void>;
	getMessages?(): Promise<unknown>;
	getCommands?(): Promise<unknown>;
	listSavedSessions?(scope: "current" | "all", callbacks?: unknown): Promise<unknown>;
	getSessionStats?(): Promise<unknown>;
	getRlmChildSnapshots?(): Promise<unknown>;
	getSessionHeader?(): Promise<unknown>;
	getSessionTree?(): Promise<unknown>;
	getModelCatalog?(): Promise<{ models: AgentConnectionModel[]; configuredProviders: string[] }>;
	getAvailableModels?(): Promise<AgentConnectionModel[]>;
	prompt(message: string, options?: { images?: ImageContent[]; streamingBehavior?: "steer" | "followUp"; queueIfBusy?: boolean }): Promise<void>;
	abort(): Promise<void>;
	abortCompaction?(): Promise<void>;
	abortBash?(): Promise<void>;
	watchSession(activeSessionId: string): Promise<{
		subscribe(listener: (event: AgentConnectionEvent) => void | Promise<void>): () => void;
		close(): Promise<void>;
	} | undefined>;
	newSession(options?: { parentSession?: string }): Promise<{ cancelled: boolean }>;
	switchSession(sessionPath: string, options?: { cwdOverride?: string }): Promise<{ cancelled: boolean }>;
	fork(entryId: string, options?: { position?: "before" | "at" }): Promise<{ cancelled: boolean; selectedText?: string }>;
	compact(customInstructions?: string): Promise<unknown>;
	setModel(provider: string, modelId: string): Promise<AgentConnectionModel>;
	setThinkingLevel(level: ThinkingLevel): Promise<void>;
	cycleModel?(direction?: "forward" | "backward"): Promise<unknown>;
	cycleThinkingLevel?(): Promise<ThinkingLevel | undefined>;
	setServiceTier?(serviceTier: "default" | "flex" | "priority" | "auto"): Promise<void>;
	setSessionName(name: string): Promise<void>;
	renameSavedSession(sessionPath: string, name: string): Promise<void>;
	exportToHtml(outputPath?: string): Promise<string>;
	exportToJsonl(outputPath?: string): Promise<string>;
	reload(): Promise<void>;
	importFromJsonl(inputPath: string, cwdOverride?: string): Promise<{ cancelled: boolean }>;
	refine(options?: { instructions?: string; rollbackId?: string; global?: boolean }): Promise<unknown>;
	startSideQuestion(id: string, question: string): Promise<void>;
	respondToExtensionUiRequest(requestId: string, response: AgentConnectionExtensionUiResponse): Promise<void>;
	setRlmMaxDepth(maxDepth: number, options?: { global?: boolean }): Promise<unknown>;
	dispose(): Promise<void>;
}

export interface DaemonBridgeDeps {
	createClient: (socketPath: string) => BridgeDaemonClient;
	ensureDaemon: (socketPath: string, spawnCwd?: string, env?: NodeJS.ProcessEnv) => Promise<void>;
	attach: (client: BridgeDaemonClient, activeSessionId: string) => Promise<BridgeSessionConnection>;
	createKernel: (options: { pythonPath?: string; cwd?: string; pythonPathEnv?: string }) => DirectReplKernel;
}

interface WatchedSession {
	connectionId: string;
	sessionId: string;
	targetSessionId?: string;
	unsubscribe: () => void;
	close?: () => Promise<void>;
}

interface SessionEntry {
	key: string;
	connection: BridgeSessionConnection;
	unsubscribe: () => void;
	active: boolean;
	/** Monotonic id of the currently active subscription; stale callbacks bail out. */
	subscriptionId: number;
	/** Event sequences already forwarded for this session (cross-stream dedup). */
	seenEventSequences: Set<number>;
	/** Last exact event signature forwarded recently (fallback when sequence missing). */
	lastEventSignature?: string;
	lastEventSignatureAtMs?: number;
	activeSessionId?: string;
	sessionId?: string;
	cwd?: string;
	sessionFile?: string;
	model?: AgentConnectionModel;
	kernel?: DirectReplKernel;
	lastNamespaceSnapshot?: Record<string, { type: string; reprPreview: string }>;
	daemonPythonSupported?: boolean;
}

const VALID_THINKING_LEVELS: readonly ThinkingLevel[] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

export function resolveStreamingBehavior(params: Record<string, unknown>): "steer" | "followUp" {
	if (params.streamingBehavior === "steer" || params.streamingBehavior === "followUp") {
		return params.streamingBehavior;
	}
	if (params.mode === "steer") return "steer";
	if (params.mode === "followUp" || params.mode === "queue") return "followUp";
	return "steer";
}

export function canonicalPath(p: string, platform: NodeJS.Platform = process.platform): string {
	const resolved = resolveRealPathWithFallback(p, platform);
	return platform === "win32" ? resolved.toLowerCase() : resolved;
}

function parseModelRef(model: string): { provider?: string; modelId: string } {
	const slash = model.indexOf("/");
	if (slash > 0) {
		return { provider: model.slice(0, slash), modelId: model.slice(slash + 1) };
	}
	return { modelId: model };
}

function unwrapDaemonData(response: { success: boolean; data?: unknown; error?: string }): unknown {
	if (!response.success) {
		throw new BridgeError("daemon_error", response.error ?? "Daemon command failed");
	}
	return response.data;
}

interface EventDedupState {
	seenEventSequences: Set<number>;
	lastEventSignature?: string;
	lastEventSignatureAtMs?: number;
}

function isDuplicateSessionEvent(state: EventDedupState, event: AgentConnectionEvent): boolean {
	const inner = event.type === "session_event" && event.event ? event.event : undefined;
	const rawSeq = inner ? (inner as unknown as Record<string, unknown>).sequence : undefined;
	if (typeof rawSeq === "number" && Number.isFinite(rawSeq) && rawSeq > 0) {
		if (state.seenEventSequences.has(rawSeq)) return true;
		state.seenEventSequences.add(rawSeq);
		if (state.seenEventSequences.size > 4096) {
			const oldest = state.seenEventSequences.values().next().value;
			if (oldest !== undefined) state.seenEventSequences.delete(oldest);
		}
		return false;
	}
	if (inner && inner.type !== "rlm_child_update" && inner.type !== "message_update" && inner.type !== "tool_execution_update") {
		// Fallback dedup for non-delta lifecycle events without sequence metadata.
		// Never dedup text_delta/thinking_delta by content: repeated tokens are legitimate.
		let sig: string;
		try {
			sig = JSON.stringify(inner);
		} catch {
			return false;
		}
		const now = Date.now();
		if (state.lastEventSignature === sig && now - (state.lastEventSignatureAtMs ?? 0) < 1500) return true;
		state.lastEventSignature = sig;
		state.lastEventSignatureAtMs = now;
	}
	return false;
}

function raceWithTimeout<T>(promise: Promise<T>, ms: number, message = "timeout"): Promise<T> {
	promise.catch(() => undefined);
	return new Promise<T>((resolveP, rejectP) => {
		const timer = setTimeout(() => rejectP(new Error(message)), ms);
		if (typeof timer.unref === "function") timer.unref();
		promise.then(
			(val) => { clearTimeout(timer); resolveP(val); },
			(err) => { clearTimeout(timer); rejectP(err); },
		);
	});
}

export interface RawCodeRun {
	stdout: string;
	stderr: string;
	resultRepr?: string;
	inspectPayloads?: Array<{ data: string; path?: string }>;
	images?: { mimeType: string; dataBase64: string; path?: string }[];
	durationMs: number;
	error?: string;
	kernelSource: "daemon" | "fallback-isolated";
}

export class DaemonBridge {
	private emitEvent: RpcEventSink = () => {};
	private readonly deps: DaemonBridgeDeps;
	private socketPath: string = process.env.PA_DAEMON_SOCKET || defaultDaemonSocketPath();
	private client: BridgeDaemonClient | undefined;
	private primary: SessionEntry | undefined;
	private readonly sessions = new Map<string, SessionEntry>();
	private readonly sessionAliases = new Map<string, SessionEntry>();
	private readonly watchers = new Map<string, WatchedSession>();
	private nextSubscriptionId = 1;
	private primaryCwd = process.cwd();
	private connectPromise: Promise<unknown> | undefined;
	private daemonReady = false;
	private readonly hub: HubRpcManager;

	constructor(deps?: Partial<DaemonBridgeDeps>) {
		this.deps = {
			createClient: deps?.createClient ?? ((socketPath) => new DaemonClient(socketPath) as unknown as BridgeDaemonClient),
			ensureDaemon: deps?.ensureDaemon ?? ((socketPath, spawnCwd, env) => {
				if (process.platform !== "win32") {
					validateUnixSocketPathLength(socketPath, process.platform);
					ensurePrivateSocketDir(socketPath, process.platform);
				}
				return ensureInteractiveDaemonRunning(socketPath, spawnCwd, env ?? daemonEnvForSocket(socketPath, process.env));
			}),
			attach:
				deps?.attach ??
				((client, activeSessionId) =>
					DaemonAgentConnection.attach(client as never, activeSessionId, {
						closeClientOnDispose: false,
						deferSessionEvents: true,
						sendClientEnv: true,
						supportsExtensionUi: true,
							recoverDaemon: () => this.ensureDaemon(),
					}) as Promise<unknown> as Promise<BridgeSessionConnection>),
			createKernel: deps?.createKernel ?? ((options) => new DirectReplKernel(options)),
		};
		this.hub = new HubRpcManager({
			getSocketPath: () => this.socketPath,
			setSocketPath: (sp) => { this.socketPath = sp; },
			getPrimaryCwd: () => this.primaryCwd,
			setPrimaryCwd: (cwd) => { this.primaryCwd = cwd; },
			getPrimaryActiveSessionId: () => this.primary?.activeSessionId,
			clearPrimaryIf: (ids) => {
				if (!this.primary) return;
				const keys = new Set(ids.filter((v): v is string => typeof v === "string" && v.length > 0));
				if (!keys.size) return;
				if ((this.primary.activeSessionId && keys.has(this.primary.activeSessionId)) || (this.primary.sessionId && keys.has(this.primary.sessionId)) || keys.has(this.primary.key)) {
					const old = this.primary;
					this.primary = undefined;
					this.retirePrimaryBinding(old);
				}
			},
			ensureDaemon: () => this.ensureDaemon(this.primaryCwd),
			ensureClient: () => this.ensureClient(),
			closeAllConnectionsForSwitch: () => this.closeAllConnectionsForSwitch(),
			attachPrimaryAfterSwitch: (options) => this.attachPrimaryAfterSwitch(options),
			detachEntryForDeletion: (entry) => {
				const real = [...new Set(this.sessions.values())].find((s) => s === entry || s.key === entry.key);
				if (real) {
					if (this.primary === real) this.primary = undefined;
					this.retirePrimaryBinding(real);
					if (real.kernel) void real.kernel.shutdown().catch(() => undefined);
				}
			},
			entriesSnapshot: () => [...new Set(this.sessions.values())],
			watchersCloseForSession: (...ids) => this.closeWatchersForSession(...ids),
			listActiveSummaries: async (client) => (await this.listActiveSummaries(client)) as unknown as Record<string, unknown>[],
			push: (event, data, sessionId) => this.push(event, data, sessionId),
		});
		void this.hub.startupPreferredDaemon().catch(() => undefined);
	}

	private clearRosterSubscription(): void {
		if (this.rosterClientUnsub) {
			try { this.rosterClientUnsub(); } catch { /* ignore */ }
			this.rosterClientUnsub = undefined;
		}
		this.rosterClient = undefined;
		this.rosterActiveOnClient = undefined;
		this.rosterResubscribeInFlight = undefined;
	}

	private closeWatcherRecord(key: string, watcher: WatchedSession): void {
		this.watchers.delete(key);
		try { watcher.unsubscribe(); } catch { /* ignore */ }
		if (watcher.close) void watcher.close().catch(() => undefined);
	}

	private closeAllConnectionsForSwitch(): void {
		this.clearRosterSubscription();
		for (const [k, w] of [...this.watchers.entries()]) {
			this.closeWatcherRecord(k, w);
		}
		for (const entry of [...new Set(this.sessions.values())]) {
			entry.active = false;
			entry.subscriptionId = 0;
			try { entry.unsubscribe(); } catch { /* ignore */ }
			if (entry.kernel) void entry.kernel.shutdown().catch(() => undefined);
			void entry.connection.dispose().catch(() => undefined);
		}
		this.sessions.clear();
		this.sessionAliases.clear();
		this.primary = undefined;
		this.daemonReady = false;
		this.clientSocketPath = undefined;
		this.ensureClientInFlight = undefined;
		if (this.client) {
			const c = this.client;
			this.client = undefined;
			try { c.close(); } catch { /* ignore */ }
		}
	}

	setEventSink(sink: RpcEventSink): void {
		this.emitEvent = sink;
	}

	private push(event: string, data: unknown, sessionId?: string): void {
		try {
			this.emitEvent(sessionId !== undefined ? { event, sessionId, data } : { event, data });
		} catch {
			// Never let a failed event sink break backend state handling.
		}
	}

	private ensureDaemonInFlight: Promise<void> | undefined;

	private ensureDaemon(spawnCwd?: string): Promise<void> {
		if (this.ensureDaemonInFlight) return this.ensureDaemonInFlight;
		const prevArgv1 = process.argv[1];
		const prevExecArgv = process.execArgv;
		if (!process.env.PA_DAEMON_USE_CURRENT_ENTRY) {
			const cliEntry = process.env.PA_DAEMON_CLI_ENTRY || this.resolveBundledCliEntry();
			if (cliEntry) {
				process.argv[1] = cliEntry;
				process.execArgv = [];
			}
		}
		const daemonEnv = daemonEnvForSocket(this.socketPath, process.env);
		if (desktopAgentDirForSocket(this.socketPath, process.env)) {
			try { prepareDesktopAgentHome(daemonEnv); } catch { /* best-effort first-run seed */ }
		}
		const restoreArgv = () => {
			this.ensureDaemonInFlight = undefined;
			process.argv[1] = prevArgv1 as string;
			process.execArgv = prevExecArgv;
		};
		try {
			this.ensureDaemonInFlight = Promise.resolve(this.deps.ensureDaemon(this.socketPath, spawnCwd, daemonEnv)).finally(restoreArgv);
		} catch (err) {
			restoreArgv();
			return Promise.reject(err);
		}
		return this.ensureDaemonInFlight;
	}

	private resolveBundledCliEntry(): string | undefined {
		const here = dirname(fileURLToPath(import.meta.url));
		return resolveBundledCliEntry(here, process.env);
	}

	async handleRequest(method: string, params: Record<string, unknown> = {}): Promise<unknown> {
		if (
			method === "daemons.list" || method === "daemons.connect" || method === "daemons.connections" ||
			method === "session.delete_saved" || method === "session.export" || method === "session.stats_detail" ||
			method === "sessions.list" || method === "sessions.saved" ||
			method === "desktop.prefs.get" || method === "desktop.prefs.set"
		) {
			return this.hub.handle(method, params);
		}
		switch (method) {
			case "settings.get":
				return this.settingsGetDesktop(params);
			case "settings.set":
				return this.settingsSetDesktop(params);
			case "settings.readModels":
			case "providers.list":
				return this.providersListDesktop();
			case "providers.upsert":
				return upsertProvider(params, this.settingsStoreHooks());
			case "providers.delete":
				return deleteProvider(params, this.settingsStoreHooks());
			case "providers.fetchRemoteModels":
				return fetchRemoteModels(params);
			case "models.upsert":
				return upsertModels(params, this.settingsStoreHooks());
			case "models.delete":
				return deleteModel(params, this.settingsStoreHooks());
			case "daemon.start":
			case "daemon.connect":
				return this.daemonConnect(params);
			case "daemon.raw":
				return this.daemonRaw(params);
			case "daemon.roster":
				return this.daemonRoster(params);
			case "session.open":
				return this.sessionOpen(params);
			case "session.new":
				return this.sessionNew(params);
			case "session.fork":
				return this.sessionFork(params);
			case "session.compact": {
				const entry = this.requireEntry(params.sessionId);
				return entry.connection.compact(params.instructions === undefined ? undefined : String(params.instructions));
			}
			case "session.rename": {
				const name = requireString(params.name ?? params.sessionName, "name");
				const sessionPath = params.sessionPath !== undefined ? String(params.sessionPath) : undefined;
				if (sessionPath) {
					const entry = this.primary;
					if (entry) {
						await entry.connection.renameSavedSession(sessionPath, name);
					} else {
						await this.ensureDaemon();
						const client = await this.ensureClient();
						unwrapDaemonData(await client.request({ type: "rename_saved_session", sessionPath, name }));
					}
					return { renamed: true, sessionPath, name };
				}
				const entry = this.requireEntry(params.sessionId);
				await entry.connection.setSessionName(name);
				return { renamed: true, name };
			}
			case "session.watch":
				return this.sessionWatch(params);
			case "session.unwatch":
				return this.sessionUnwatch(params);
			case "prompt.send":
			case "session.prompt":
			case "prompt":
				return this.promptSend(params);
			case "agent.abort": {
				const entry = this.requireEntry(params.sessionId);
				await entry.connection.abort();
				return { aborted: true };
			}
			case "model.set":
				return this.modelSet(params);
			case "thinking.set":
				return this.thinkingSet(params);
			case "models.list":
				return this.modelsList();
			case "slash.execute":
				return this.slashExecute(params);
			case "python.exec":
				return this.pythonExec(params);
			case "inspect.list":
				return this.inspectList(params);
			case "inspect.eval":
				return this.inspectEval(params);
			case "inspect.assign":
				return this.inspectAssign(params);
			case "inspect.delete":
				return this.inspectDelete(params);
			case "extension_ui.respond":
				return this.extensionUiRespond(params);
			case "session.getState":
				return this.requireEntry(params.sessionId).connection.getState();
			case "session.getSnapshot":
				return this.requireEntry(params.sessionId).connection.getInitialSnapshot();
			case "session.getMessages": {
				const conn = this.requireEntry(params.sessionId).connection;
				return conn.getMessages ? conn.getMessages() : [];
			}
			case "session.history":
				return this.sessionHistory(params);
			case "session.stats":
				return this.sessionStats(params);
			case "agent.topology":
				return this.agentTopology(params);
			case "inspect.detail":
				return this.inspectDetail(params);
			case "inspect.refresh":
				return this.inspectRefresh(params);
			default:
				// Generic raw passthrough: daemon.<commandType> forwards directly to client.request.
				if (method.startsWith("daemon.") && method.length > "daemon.".length) {
					const cmdType = method.slice("daemon.".length);
					return this.daemonRaw({ ...params, type: cmdType });
				}
				throw new BridgeError("method_not_found", `Unknown method: ${method}`);
		}
	}

	private clientSocketPath: string | undefined;
	private ensureClientInFlight: { socketPath: string; promise: Promise<BridgeDaemonClient> } | undefined;

	private async ensureClient(): Promise<BridgeDaemonClient> {
		const targetSocket = this.socketPath;
		const targetKey = normalizeSocketKey(targetSocket);
		if (this.client && this.clientSocketPath !== undefined && normalizeSocketKey(this.clientSocketPath) !== targetKey) {
			const oldClient = this.client;
			this.client = undefined;
			this.clientSocketPath = undefined;
			this.clearRosterSubscription();
			try { oldClient.close(); } catch { /* ignore */ }
		}
		if (this.client?.isConnected) return this.client;
		if (this.ensureClientInFlight && normalizeSocketKey(this.ensureClientInFlight.socketPath) === targetKey) {
			return this.ensureClientInFlight.promise;
		}
		if (this.client) {
			const oldClient = this.client;
			this.client = undefined;
			this.clientSocketPath = undefined;
			this.clearRosterSubscription();
			try { oldClient.close(); } catch { /* ignore */ }
		}
		const connectPromise = (async (): Promise<BridgeDaemonClient> => {
			const client = this.deps.createClient(targetSocket);
			client.onClose(() => {
				if (this.rosterActiveOnClient === client) {
					this.rosterActiveOnClient = undefined;
				}
				if (this.client !== client) return;
				this.daemonReady = false;
				this.push("daemon.disconnected", { socketPath: targetSocket });
			});
			try {
				await client.connect(15_000);
			} catch (err) {
				try { client.close(); } catch { /* ignore */ }
				throw err;
			}
			// If socketPath switched while connecting, close the stale client and reconnect to the current socket.
			if (normalizeSocketKey(this.socketPath) !== targetKey) {
				try { client.close(); } catch { /* ignore */ }
				return this.ensureClient();
			}
			client.enableAutoReconnect?.({
				recoverDaemon: () => this.ensureDaemon(),
				timeoutMs: 30_000,
				onStatus: (status) => {
					if (this.rosterActiveOnClient === client) {
						this.rosterActiveOnClient = undefined;
					}
					if (status.status === "connected" && this.client === client && this.rosterSubscribed) {
						void this.resubscribeRoster(client);
					}
				},
			});
			this.client = client;
			this.clientSocketPath = targetSocket;
			if (this.rosterSubscribed) {
				void this.resubscribeRoster(client);
			}
			return client;
		})();
		const flight = { socketPath: targetSocket, promise: connectPromise };
		this.ensureClientInFlight = flight;
		try {
			return await connectPromise;
		} finally {
			if (this.ensureClientInFlight === flight) {
				this.ensureClientInFlight = undefined;
			}
		}
	}

	private async daemonConnect(params: Record<string, unknown>): Promise<unknown> {
		if (this.connectPromise) return this.connectPromise;
		this.connectPromise = this.doDaemonConnect(params).finally(() => {
			this.connectPromise = undefined;
		});
		return this.connectPromise;
	}

	private async doDaemonConnect(params: Record<string, unknown>): Promise<unknown> {
		const cwd = typeof params.cwd === "string" ? params.cwd : process.cwd();
		const sessionPath = typeof params.sessionPath === "string" ? params.sessionPath : undefined;
		const activeSessionId = typeof params.activeSessionId === "string" ? params.activeSessionId : undefined;
		this.primaryCwd = cwd;
		if (typeof params.socketPath === "string" && params.socketPath) {
			this.socketPath = params.socketPath;
		}
		await this.ensureDaemon(cwd);
		const client = await this.ensureClient();

		let summary: SessionSummary | undefined;
		let targetActiveSessionId = activeSessionId;
		if (sessionPath) {
			const active = await this.listActiveSummaries(client);
			const resolvedSessionPath = resolveRealPathWithFallback(sessionPath);
			const canon = canonicalPath(sessionPath);
			summary = active.find((s) => s.sessionFile && canonicalPath(s.sessionFile) === canon && s.activeSessionId);
			if (summary) {
				targetActiveSessionId = summary.activeSessionId;
			} else {
				const createAgentDir = this.resolveSessionCreateAgentDir();
				const created = unwrapDaemonData(
					await client.request({
						type: "create",
						sessionPath: resolvedSessionPath,
						config: {
							cwd,
							...(createAgentDir ? { agentDir: createAgentDir } : {}),
							executionMode: "interactive",
						},
						env: collectDaemonClientEnv(),
						launchEnv: this.collectLaunchEnvForCurrentSocket(),
						lifecycle: "resident",
					}, 60_000),
				) as SessionSummary;
				summary = created;
				targetActiveSessionId = created.activeSessionId;
			}
		} else if (!targetActiveSessionId) {
			const active = await this.listActiveSummaries(client);
			summary = active.find((s) => s.cwd === cwd && s.runtimeKind !== "subagent") ?? active.find((s) => s.runtimeKind !== "subagent");
			if (summary?.activeSessionId) {
				targetActiveSessionId = summary.activeSessionId;
			} else {
				const createAgentDir = this.resolveSessionCreateAgentDir();
				const created = unwrapDaemonData(
					await client.request({
						type: "create",
						config: {
							cwd,
							...(createAgentDir ? { agentDir: createAgentDir } : {}),
							executionMode: "interactive",
						},
						env: collectDaemonClientEnv(),
						launchEnv: this.collectLaunchEnvForCurrentSocket(),
						lifecycle: "resident",
					}, 60_000),
				) as SessionSummary;
				summary = created;
				targetActiveSessionId = created.activeSessionId;
			}
		}

		if (!targetActiveSessionId) {
			throw new BridgeError("daemon_error", "No activeSessionId available to attach");
		}

		const { state, reused } = await this.attachPrimarySession(client, targetActiveSessionId);
		this.push("daemon.ready", { activeSessionId: state.activeSessionId, cwd: state.cwd, socketPath: this.socketPath }, state.activeSessionId);
		return { state, reused };
	}

	private async attachPrimarySession(
		client: BridgeDaemonClient,
		targetActiveSessionId: string,
	): Promise<{ state: AgentConnectionState; reused: boolean }> {
		// Reuse an existing primary connection when attaching to the same activeSessionId.
		if (this.primary && (this.primary.activeSessionId === targetActiveSessionId || this.primary.key === targetActiveSessionId)) {
			this.closeWatchersForSession(targetActiveSessionId, this.primary.sessionId);
			await this.initialSync(this.primary);
			this.daemonReady = true;
			const state = await this.primary.connection.getState();
			this.updateEntryMetadata(this.primary, state);
			return { state, reused: true };
		}
		// If a non-primary attached entry already streams this session, promote it instead
		// of attaching a second connection and duplicating every delta.
		const alreadyAttached = this.findEntryByAnySessionId(targetActiveSessionId);
		if (alreadyAttached && alreadyAttached !== this.primary) {
			const oldPrimary = this.primary;
			this.primary = alreadyAttached;
			if (oldPrimary) this.retirePrimaryBinding(oldPrimary);
			await this.initialSync(alreadyAttached);
			this.daemonReady = true;
			const state = await alreadyAttached.connection.getState();
			this.updateEntryMetadata(alreadyAttached, state);
			return { state, reused: true };
		}

		if (this.primary) {
			const oldPrimary = this.primary;
			this.primary = undefined;
			this.retirePrimaryBinding(oldPrimary);
		}

		const connection = await this.deps.attach(client, targetActiveSessionId);
		const entry = this.registerSessionEntry(connection, targetActiveSessionId);
		this.primary = entry;
		await this.initialSync(entry);
		this.daemonReady = true;
		const state = await entry.connection.getState();
		this.updateEntryMetadata(entry, state);
		return { state, reused: false };
	}

	private async attachPrimaryAfterSwitch(options: {
		activeSessionId?: string;
		cwd?: string;
	}): Promise<{ activeSessionId?: string; cwd?: string }> {
		const client = await this.ensureClient();
		let resolvedActiveSessionId = options.activeSessionId;
		let resolvedCwd = options.cwd;
		if (resolvedActiveSessionId) {
			try {
				const { state } = await this.attachPrimarySession(client, resolvedActiveSessionId);
				resolvedActiveSessionId = state.activeSessionId ?? resolvedActiveSessionId;
				if (state.cwd) {
					resolvedCwd = state.cwd;
					this.primaryCwd = state.cwd;
				}
			} catch {
				// Target session may have exited right as we switched; keep client connected.
				resolvedActiveSessionId = undefined;
			}
		}
		if (this.rosterSubscribed) {
			await this.resubscribeRoster(client);
		}
		return { activeSessionId: resolvedActiveSessionId, cwd: resolvedCwd };
	}

	private async initialSync(entry: SessionEntry): Promise<void> {
		// Only the primary attached connection has deferSessionEvents=true, so flush its
		// deferred events once. Never subscribe a second connection to the same session.
		await entry.connection.flushBufferedSessionEvents?.();
		await entry.connection.getInitialSnapshot();
		const state = await entry.connection.getState();
		this.updateEntryMetadata(entry, state);
		this.closeWatchersForSession(entry.activeSessionId, entry.sessionId, entry.key);
	}

	private updateEntryMetadata(entry: SessionEntry, state: AgentConnectionState): void {
		if (state.activeSessionId) entry.activeSessionId = state.activeSessionId;
		if (state.sessionId) entry.sessionId = state.sessionId;
		if (state.cwd) entry.cwd = state.cwd;
		if (state.sessionFile) entry.sessionFile = state.sessionFile;
		if (state.model) entry.model = state.model;
		this.indexSessionEntryAliases(entry);
		this.closeWatchersForSession(entry.activeSessionId, entry.sessionId, entry.key);
	}

	private registerSessionEntry(connection: BridgeSessionConnection, activeSessionId: string): SessionEntry {
		const key = activeSessionId;
		const existing = this.sessions.get(key) ?? this.findAttachedEntryByActiveId(activeSessionId);
		// Close any pre-existing watcher subscriptions for this session so a watcher
		// and an attached primary connection never stream the same session twice.
		this.closeWatchersForSession(activeSessionId);
		if (existing) {
			// Strict single-subscription invariant: always unsubscribe the previous
			// connection's listener before subscribing the replacement connection.
			existing.active = false;
			try { existing.unsubscribe(); } catch { /* ignore */ }
			existing.unsubscribe = () => {};
			if (existing.connection !== connection) {
				void existing.connection.dispose().catch(() => undefined);
			}
		}
		const entry: SessionEntry = existing ?? {
			key,
			connection,
			unsubscribe: () => {},
			active: true,
			subscriptionId: 0,
			seenEventSequences: new Set<number>(),
		};
		entry.key = key;
		entry.connection = connection;
		entry.active = true;
		entry.activeSessionId = activeSessionId;
		const subscriptionId = ++this.nextSubscriptionId;
		entry.subscriptionId = subscriptionId;
		const unsubscribe = connection.subscribe((event) => {
			if (!entry.active || entry.subscriptionId !== subscriptionId) return;
			this.onSessionConnectionEvent(entry, event, activeSessionId);
		});
		entry.unsubscribe = () => {
			try { unsubscribe(); } catch { /* ignore */ }
		};
		this.indexSessionEntryAliases(entry);
		// Register by persisted sessionId too once known.
		void connection.getState().then((st) => {
			if (entry.active && entry.subscriptionId === subscriptionId) {
				this.updateEntryMetadata(entry, st);
			}
		}).catch(() => undefined);
		return entry;
	}

	private onSessionConnectionEvent(entry: SessionEntry, event: AgentConnectionEvent, fallbackSessionId: string): void {
		if (!entry.active) return;
		if (isDuplicateSessionEvent(entry, event)) return;
		const sid = entry.activeSessionId ?? fallbackSessionId;
		if (event.type === "session_replaced" || event.type === "session_resynced") {
			// Keep both activeSessionId and persistent sessionId mappings in sync.
			const st = event.type === "session_replaced" ? event.state : event.snapshot.state;
			if (st) this.updateEntryMetadata(entry, st);
			this.closeWatchersForSession(entry.activeSessionId ?? sid);
			this.push("session.replaced", event, st?.activeSessionId ?? sid);
			return;
		}
		if (event.type === "extension_ui_request") {
			this.push("extension_ui_request", { ...event.request, sessionId: sid }, sid);
			return;
		}
		if (event.type === "closed") {
			entry.active = false;
			this.push("session.closed", { error: event.error, activeSessionId: sid }, sid);
			return;
		}
		this.push("session.event", { activeSessionId: sid, ...event }, sid);
	}

	private indexSessionEntryAliases(entry: SessionEntry): void {
		this.sessions.set(entry.key, entry);
		if (entry.activeSessionId) {
			this.sessions.set(entry.activeSessionId, entry);
			this.sessionAliases.set(entry.activeSessionId, entry);
		}
		if (entry.sessionId) {
			this.sessionAliases.set(entry.sessionId, entry);
		}
	}

	private findEntryByAnySessionId(id: string): SessionEntry | undefined {
		const trimmed = id.trim();
		if (!trimmed) return undefined;
		const direct = this.sessions.get(trimmed) ?? this.sessionAliases.get(trimmed);
		if (direct?.active) return direct;
		return Array.from(new Set(this.sessions.values())).find(
			(e) =>
				e.active &&
				(e.activeSessionId === trimmed ||
					e.sessionId === trimmed ||
					e.key === trimmed ||
					(typeof (e as unknown as Record<string, unknown>).agentId === "string" && (e as unknown as Record<string, unknown>).agentId === trimmed) ||
					(typeof (e as unknown as Record<string, unknown>).rlmChildId === "string" && (e as unknown as Record<string, unknown>).rlmChildId === trimmed)),
		);
	}

	private collectSessionTargetIds(params: Record<string, unknown>): string[] {
		const out: string[] = [];
		const push = (v: unknown) => {
			if (typeof v === "string" && v.trim() && !out.includes(v.trim())) out.push(v.trim());
		};
		// Prefer explicit sessionId, then activeSessionId, agentId, activeSessionId aliases.
		push(params.sessionId);
		push(params.activeSessionId);
		push(params.agentId);
		push(params.targetSessionId);
		push(params.targetAgentId);
		push((params.target as Record<string, unknown> | undefined)?.sessionId);
		push((params.target as Record<string, unknown> | undefined)?.agentId);
		return out;
	}

	private async resolveEntryForInspect(params: Record<string, unknown>): Promise<SessionEntry> {
		const ids = this.collectSessionTargetIds(params);
		for (const id of ids) {
			const entry = this.findEntryByAnySessionId(id) ?? this.sessions.get(id);
			if (entry?.active) {
				if (!entry.activeSessionId) entry.activeSessionId = id;
				return this.ensureEntryStreaming(entry);
			}
			const byFile = Array.from(new Set(this.sessions.values())).find((e) => e.active && e.sessionFile === id);
			if (byFile) return this.ensureEntryStreaming(byFile);
		}
		if (ids.length === 0) {
			return this.requireEntry(undefined);
		}
		// Unknown id: resolve via daemon `list` (activeSessionId, sessionId, rlmChildId, id or sessionFile).
		// Never silently fall back to `primary` when a concrete target id was requested.
		const primaryTarget = ids[0]!;
		return this.attachSessionById(primaryTarget, ids);
	}

	private async attachSessionById(primaryId: string, candidateIds: string[]): Promise<SessionEntry> {
		try {
			await this.ensureDaemon(this.primaryCwd);
			const client = await this.ensureClient();
			const summaries = await this.listActiveSummaries(client);
			const idSet = new Set(candidateIds);
			const match = summaries.find((s) => {
				const rec = s as unknown as Record<string, unknown>;
				return (
					(s.activeSessionId && idSet.has(s.activeSessionId)) ||
					(s.sessionId && idSet.has(s.sessionId)) ||
					(rec.id && typeof rec.id === "string" && idSet.has(rec.id)) ||
					(rec.childId && typeof rec.childId === "string" && idSet.has(rec.childId)) ||
					(rec.rlmChildId && typeof rec.rlmChildId === "string" && idSet.has(rec.rlmChildId)) ||
					(rec.agentId && typeof rec.agentId === "string" && idSet.has(rec.agentId)) ||
					(s.sessionFile && idSet.has(s.sessionFile))
				);
			});
			const targetActiveId = match?.activeSessionId || (match?.id && !match?.sessionFile ? match.id : undefined);
			if (!targetActiveId) {
				// Some daemon versions accept non-active session ids via switch/create; do not attach blindly.
				throw new BridgeError(
					"session_not_found",
					`Session ${primaryId} is not an active runtime on the connected daemon. Open the session first.`,
				);
			}
			const already = this.findEntryByAnySessionId(targetActiveId);
			if (already) {
				for (const id of candidateIds) this.sessionAliases.set(id, already);
				if (match?.rlmChildId) this.sessionAliases.set(match.rlmChildId, already);
				return this.ensureEntryStreaming(already);
			}
			const connection = await this.deps.attach(client, targetActiveId);
			const entry = this.registerSessionEntry(connection, targetActiveId);
			if (match?.sessionId) entry.sessionId = match.sessionId;
			this.indexSessionEntryAliases(entry);
			if (match?.rlmChildId) this.sessionAliases.set(match.rlmChildId, entry);
			for (const id of candidateIds) this.sessionAliases.set(id, entry);
			this.closeWatchersForSession(targetActiveId, entry.sessionId, ...candidateIds);
			return this.ensureEntryStreaming(entry);
		} catch (err) {
			if (err instanceof BridgeError && err.code === "session_not_found") throw err;
			throw new BridgeError(
				"session_not_found",
				`Session ${primaryId} could not be resolved on the connected daemon: ${err instanceof Error ? err.message : String(err)}`,
			);
		}
	}

	private isSessionIdMatch(entry: SessionEntry, id: string): boolean {
		if (entry.activeSessionId === id || entry.sessionId === id || entry.key === id) return true;
		const viaAlias = this.sessionAliases.get(id);
		return viaAlias === entry || (!viaAlias && entry.sessionId !== undefined && id === entry.sessionId);
	}

	private closeWatchersForSession(...ids: (string | undefined)[]): void {
		const targets = new Set(ids.filter((v): v is string => typeof v === "string" && v.length > 0));
		if (targets.size === 0) return;
		for (const [k, w] of [...this.watchers.entries()]) {
			if (targets.has(w.sessionId) || (w.targetSessionId && targets.has(w.targetSessionId))) {
				this.closeWatcherRecord(k, w);
			}
		}
	}

	private retirePrimaryBinding(entry: SessionEntry): void {
		entry.active = false;
		entry.subscriptionId = 0;
		try { entry.unsubscribe(); } catch { /* ignore */ }
		entry.unsubscribe = () => {};
		if (entry.kernel) {
			void entry.kernel.shutdown().catch(() => undefined);
			entry.kernel = undefined;
		}
		void entry.connection.dispose().catch(() => undefined);
		this.removeSessionEntry(entry);
	}

	private removeSessionEntry(entry: SessionEntry): void {
		for (const [k, v] of this.sessions) {
			if (v === entry) this.sessions.delete(k);
		}
		for (const [k, v] of this.sessionAliases) {
			if (v === entry) this.sessionAliases.delete(k);
		}
	}

	private async daemonRaw(params: Record<string, unknown>): Promise<unknown> {
		const nested = isRecord(params.command) ? params.command : undefined;
		const rawSource = nested ?? params;
		const commandType = requireString(rawSource.type ?? params.type, "type");
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();
		const command: Record<string, unknown> = { ...rawSource, type: commandType };
		const globalCommands = new Set([
			"list", "create", "list_saved_sessions", "delete_saved_session", "rename_saved_session",
			"roster_subscribe", "roster_unsubscribe", "shutdown", "restart", "prepare_update_restart", "list_agent_peers",
		]);
		if (!globalCommands.has(commandType) && command.activeSessionId === undefined) {
			if (typeof command.sessionId === "string" && command.sessionId) {
				const known = this.findEntryByAnySessionId(command.sessionId);
				if (known?.activeSessionId) command.activeSessionId = known.activeSessionId;
			}
			if (command.activeSessionId === undefined && this.primary?.activeSessionId) {
				command.activeSessionId = this.primary.activeSessionId;
			}
		}
		if (commandType === "prompt" || commandType === "prompt_and_wait") {
			command.streamingBehavior = resolveStreamingBehavior(command);
			if (command.queueIfBusy === undefined) command.queueIfBusy = true;
			// Never silently drop a prompt sent to a non-primary session id via daemon.raw.
			if (command.activeSessionId === this.primary?.activeSessionId && typeof command.sessionId === "string" && command.sessionId) {
				const known = this.findEntryByAnySessionId(command.sessionId);
				if (known?.activeSessionId && known.activeSessionId !== this.primary?.activeSessionId) {
					command.activeSessionId = known.activeSessionId;
				}
			}
		}
		const timeoutMs = typeof params.timeoutMs === "number"
			? params.timeoutMs
			: typeof command.timeoutMs === "number"
				? (command.timeoutMs as number)
				: commandType === "prompt_and_wait" || commandType === "wait_for_headless_completion"
					? -1
					: 60_000;
		delete command.timeoutMs;
		const res = timeoutMs < 0
			? await client.request(command as { type: string })
			: await client.request(command as { type: string }, timeoutMs);
		return unwrapDaemonData(res);
	}

	private rosterSubscribed = false;
	private rosterClientUnsub?: () => void;
	private rosterClient?: BridgeDaemonClient;
	private rosterActiveOnClient?: BridgeDaemonClient;
	private rosterResubscribeInFlight?: { client: BridgeDaemonClient; promise: Promise<void> };

	private attachRosterMessageListener(client: BridgeDaemonClient): void {
		if (this.rosterClientUnsub && this.rosterClient === client) return;
		if (this.rosterClientUnsub) {
			try { this.rosterClientUnsub(); } catch { /* ignore */ }
			this.rosterClientUnsub = undefined;
		}
		this.rosterClient = undefined;
		const rawClient = client as unknown as { onMessage?: (listener: (msg: unknown) => void) => () => void };
		if (rawClient.onMessage) {
			this.rosterClient = client;
			this.rosterClientUnsub = rawClient.onMessage((msg: unknown) => {
				if (this.rosterClient !== client) return;
				if (isRecord(msg) && (msg.type === "event" || msg.type === "roster_update")) {
					const inner = isRecord(msg.event) ? msg.event : msg;
					if (isRecord(inner) && inner.type === "roster_update") {
						this.push("roster.update", inner.data ?? inner, this.primary?.activeSessionId);
					}
				}
			});
		}
	}

	private resubscribeRoster(client: BridgeDaemonClient): Promise<void> {
		if (!this.rosterSubscribed || this.client !== client || !client.isConnected) {
			return Promise.resolve();
		}
		if (this.rosterActiveOnClient === client) {
			this.attachRosterMessageListener(client);
			return Promise.resolve();
		}
		if (this.rosterResubscribeInFlight?.client === client) {
			return this.rosterResubscribeInFlight.promise;
		}
		const promise = (async () => {
			try {
				const res = await client.request({ type: "roster_subscribe" }, 10_000);
				if (!res.success) return;
				if (!this.rosterSubscribed || this.client !== client) return;
				this.attachRosterMessageListener(client);
				this.rosterActiveOnClient = client;
			} catch {
				// Best-effort resubscribe; a later reconnect or explicit daemon.roster call can retry.
			}
		})();
		const flight = { client, promise };
		this.rosterResubscribeInFlight = flight;
		return promise.finally(() => {
			if (this.rosterResubscribeInFlight === flight) {
				this.rosterResubscribeInFlight = undefined;
			}
		});
	}

	private async daemonRoster(params: Record<string, unknown>): Promise<unknown> {
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();
		const action = typeof params.action === "string" ? params.action : "subscribe";
		if (action === "subscribe") {
			const res = await client.request({ type: "roster_subscribe" });
			unwrapDaemonData(res);
			this.rosterSubscribed = true;
			this.attachRosterMessageListener(client);
			this.rosterActiveOnClient = client;
			return { subscribed: true, result: res.data };
		}
		this.rosterSubscribed = false;
		const res = await client.request({ type: "roster_unsubscribe" });
		unwrapDaemonData(res);
		this.clearRosterSubscription();
		return { subscribed: false, result: res.data };
	}

	private async listActiveSummaries(client: BridgeDaemonClient): Promise<SessionSummary[]> {
		const data = unwrapDaemonData(await client.request({ type: "list" }, 30_000));
		if (isRecord(data) && Array.isArray(data.sessions)) {
			return data.sessions.filter(isRecord).map((s) => s as unknown as SessionSummary);
		}
		return [];
	}

	private requireEntry(sessionId?: unknown): SessionEntry {
		if (!this.primary) {
			throw new BridgeError("not_connected", "Daemon is not connected yet. Call daemon.start or daemon.connect first.");
		}
		if (sessionId === undefined || sessionId === null || sessionId === "") {
			return this.primary;
		}
		const sid = String(sessionId).trim();
		const byAny = this.findEntryByAnySessionId(sid);
		if (byAny) return byAny;
		for (const entry of new Set(this.sessions.values())) {
			if (entry.sessionFile === sid) return entry;
		}
		if (this.primary.activeSessionId === sid || this.primary.sessionId === sid) return this.primary;
		throw new BridgeError("session_not_found", `Session is not attached in gui-host: ${sid}. Use session.open or session.watch first.`);
	}

	/**
	 * Read the original workspace cwd from the first JSONL header record of a session file.
	 * Never rely on this.primaryCwd for existing sessions: passing current cwd as daemon config.cwd
	 * acts as cwdOverride and moves the session into the caller's workspace group.
	 */
	private readSessionOriginalCwd(sessionPath: string): string | undefined {
		try {
			const fd = openSync(sessionPath, "r");
			try {
				const buf = Buffer.alloc(8192);
				const bytesRead = readSync(fd, buf, 0, buf.length, 0);
				const chunk = buf.subarray(0, bytesRead).toString("utf8");
				const newline = chunk.indexOf("\n");
				const firstLine = (newline >= 0 ? chunk.slice(0, newline) : chunk).trim();
				if (!firstLine) return undefined;
				const parsed: unknown = JSON.parse(firstLine);
				if (isRecord(parsed) && typeof parsed.cwd === "string" && parsed.cwd.trim()) {
					return parsed.cwd.trim();
				}
			} finally {
				closeSync(fd);
			}
		} catch {
			// Best-effort header read; caller falls back to params.cwd only if explicitly supplied.
		}
		return undefined;
	}

	private async sessionOpen(params: Record<string, unknown>): Promise<unknown> {
		const sessionPathParam = typeof params.sessionPath === "string" && params.sessionPath.trim() ? params.sessionPath.trim() : undefined;
		const activeIdParam = (typeof params.activeSessionId === "string" && params.activeSessionId.trim() ? params.activeSessionId.trim() : undefined)
			?? (typeof params.sessionId === "string" && params.sessionId.trim() ? params.sessionId.trim() : undefined)
			?? (typeof params.rlmChildId === "string" && params.rlmChildId.trim() ? params.rlmChildId.trim() : undefined);
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();
		// Check if already active in daemon.
		const active = await this.listActiveSummaries(client);
		let summary: SessionSummary | undefined;
		if (activeIdParam) {
			summary = active.find((s) =>
				s.activeSessionId === activeIdParam ||
				s.sessionId === activeIdParam ||
				s.id === activeIdParam ||
				s.rlmChildId === activeIdParam,
			);
			if (!summary && !sessionPathParam) {
				throw new BridgeError("session_not_found", `Active session ${activeIdParam} was not found on the connected daemon.`);
			}
		}
		if (!summary && sessionPathParam) {
			const canonTmp = canonicalPath(sessionPathParam);
			summary = active.find((s) => s.sessionFile && canonicalPath(s.sessionFile) === canonTmp);
		}
		const sessionPath = sessionPathParam ?? summary?.sessionFile ?? "";
		const resolvedSessionPath = sessionPath ? resolveRealPathWithFallback(sessionPath) : "";
		const paramCwd = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : undefined;
		const headerCwd = resolvedSessionPath ? this.readSessionOriginalCwd(resolvedSessionPath) : undefined;
		// For an existing session file, its own recorded cwd wins; never substitute this.primaryCwd.
		const originalCwd = summary?.cwd ?? headerCwd ?? paramCwd;
		if (!sessionPath && summary) {
			// Session is already active on daemon (e.g. RLM subagent with no standalone file path yet): attach directly.
			const targetActiveId = summary.activeSessionId;
			if (!targetActiveId) throw new BridgeError("daemon_error", "Active session summary has no activeSessionId");
			const existing = this.findEntryByAnySessionId(targetActiveId);
			if (existing) {
				if (summary.rlmChildId) this.sessionAliases.set(summary.rlmChildId, existing);
				if (params.setPrimary !== false) {
					this.primary = existing;
				}
				return { state: await existing.connection.getState(), activeSessionId: targetActiveId, reused: true };
			}
			const connection = await this.deps.attach(client, targetActiveId);
			const entry = this.registerSessionEntry(connection, targetActiveId);
			if (summary.rlmChildId) this.sessionAliases.set(summary.rlmChildId, entry);
			await this.initialSync(entry);
			if (params.setPrimary !== false) {
				this.primary = entry;
			}
			return { state: await entry.connection.getState(), activeSessionId: targetActiveId, attached: true };
		}
		const summaryActiveId = summary?.activeSessionId;
		if (summaryActiveId && this.primary && (this.primary.activeSessionId === summaryActiveId || this.primary.key === summaryActiveId)) {
			if (summary?.rlmChildId) this.sessionAliases.set(summary.rlmChildId, this.primary);
			this.closeWatchersForSession(summaryActiveId, this.primary.sessionId);
			return { state: await this.primary.connection.getState(), activeSessionId: summaryActiveId, openedInPlace: true };
		}
		// Open in a separate attached connection so other sessions stay alive.
		let targetActiveId = summary?.activeSessionId;
		if (!targetActiveId) {
			const createAgentDir = this.resolveSessionCreateAgentDir();
			summary = unwrapDaemonData(
				await client.request({
					type: "create",
					sessionPath: resolvedSessionPath,
					config: {
						...(originalCwd ? { cwd: originalCwd } : {}),
						...(createAgentDir ? { agentDir: createAgentDir } : {}),
						executionMode: "interactive",
					},
					env: collectDaemonClientEnv(),
					launchEnv: this.collectLaunchEnvForCurrentSocket(),
					lifecycle: "resident",
				}, 60_000),
			) as SessionSummary;
			targetActiveId = summary.activeSessionId;
		}
		if (!targetActiveId) throw new BridgeError("daemon_error", "Could not resolve activeSessionId for session.open");
		// If already attached (primary or secondary), reuse its single subscription.
		const existing = this.findEntryByAnySessionId(targetActiveId) ?? this.findEntryByAnySessionId(sessionPath);
		if (existing) {
			if (summary?.rlmChildId) this.sessionAliases.set(summary.rlmChildId, existing);
			if (params.setPrimary !== false) {
				this.primary = existing;
			}
			const state = await existing.connection.getState();
			this.updateEntryMetadata(existing, state);
			this.closeWatchersForSession(state.activeSessionId, state.sessionId, targetActiveId);
			return { state, activeSessionId: state.activeSessionId ?? targetActiveId, reused: true };
		}
		const connection = await this.deps.attach(client, targetActiveId);
		const entry = this.registerSessionEntry(connection, targetActiveId);
		if (summary?.rlmChildId) this.sessionAliases.set(summary.rlmChildId, entry);
		await this.initialSync(entry);
		if (params.setPrimary !== false) {
			this.primary = entry;
		}
		const state = await entry.connection.getState();
		this.updateEntryMetadata(entry, state);
		return { state, activeSessionId: state.activeSessionId ?? targetActiveId };
	}

	private async sessionNew(params: Record<string, unknown>): Promise<unknown> {
		const cwd = typeof params.cwd === "string" && params.cwd ? params.cwd : this.primaryCwd;
		const modelRef = typeof params.model === "string" ? params.model : undefined;
		const thinking = typeof params.thinkingLevel === "string" ? params.thinkingLevel : undefined;
		await this.ensureDaemon(cwd);
		const client = await this.ensureClient();
		const createAgentDir = this.resolveSessionCreateAgentDir();
		const createSessionDir = this.resolveSessionCreateSessionDir();
		const created = unwrapDaemonData(
			await client.request({
				type: "create",
				config: {
					cwd,
					...(createAgentDir ? { agentDir: createAgentDir } : {}),
					...(createSessionDir ? { sessionDir: createSessionDir } : {}),
					executionMode: "interactive",
					...(modelRef ? { model: modelRef } : {}),
					...(thinking ? { thinking } : {}),
				},
				env: collectDaemonClientEnv(),
				launchEnv: this.collectLaunchEnvForCurrentSocket(),
				lifecycle: "resident",
			}, 60_000),
		) as SessionSummary;
		if (!created.activeSessionId) throw new BridgeError("daemon_error", "session.new returned no activeSessionId");
		const existing = this.findEntryByAnySessionId(created.activeSessionId);
		if (existing) {
			if (params.setPrimary !== false) {
				const oldPrimary = this.primary;
				this.primary = existing;
				if (oldPrimary && oldPrimary !== existing) this.retirePrimaryBinding(oldPrimary);
			}
			this.closeWatchersForSession(created.activeSessionId, existing.sessionId);
			return { state: await existing.connection.getState(), activeSessionId: created.activeSessionId, reused: true };
		}
		const connection = await this.deps.attach(client, created.activeSessionId);
		const entry = this.registerSessionEntry(connection, created.activeSessionId);
		await this.initialSync(entry);
		if (modelRef && !params.modelApplied) {
			// Ensure model set if daemon create did not resolve model spec string.
			try {
				await this.applyModel(entry, modelRef);
			} catch {
				// Keep going if create already applied or model catalog needs refresh.
			}
		}
		if (thinking) await entry.connection.setThinkingLevel(this.parseThinking(thinking));
		if (params.setPrimary !== false) {
			const oldPrimary = this.primary;
			this.primary = entry;
			if (oldPrimary && oldPrimary !== entry) {
				this.retirePrimaryBinding(oldPrimary);
			}
		}
		this.closeWatchersForSession(entry.activeSessionId, entry.sessionId, entry.key);
		const state = await entry.connection.getState();
		return { state, activeSessionId: state.activeSessionId ?? created.activeSessionId };
	}

	private async sessionFork(params: Record<string, unknown>): Promise<unknown> {
		const sessionPathParam = typeof params.sessionPath === "string" && params.sessionPath ? params.sessionPath : undefined;
		const cwdParam = typeof params.cwd === "string" && params.cwd ? params.cwd : undefined;
		const entryIdParam = typeof params.entryId === "string" && params.entryId ? params.entryId : undefined;
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();

		const entry = this.requireEntry(sessionPathParam ? undefined : params.sessionId);
		const state = await entry.connection.getState().catch(() => undefined);
		const activeSessionId = entry.activeSessionId ?? state?.activeSessionId;
		const sessionFile = sessionPathParam ?? entry.sessionFile ?? state?.sessionFile;

		// Case A: explicit entryId -> fork live session at that entry via official AgentConnection.fork.
		if (entryIdParam && activeSessionId) {
			const position = params.position === "before" ? "before" : "at";
			return entry.connection.fork(entryIdParam, { position });
		}

		// Case B: sessionPath without entryId -> fork saved session file into a new session file, then open it.
		if (sessionPathParam && (!activeSessionId || canonicalPath(sessionPathParam) !== (sessionFile ? canonicalPath(sessionFile) : ""))) {
			const sessionDir = params.sessionDir ? String(params.sessionDir) : undefined;
			const targetCwd = cwdParam ?? SessionManager.open(sessionPathParam).getCwd();
			const forked = SessionManager.forkFrom(sessionPathParam, targetCwd, sessionDir);
			const forkedPath = forked.getSessionFile();
			const opened = await this.sessionOpen({ sessionPath: forkedPath });
			return { ...(isRecord(opened) ? opened : { result: opened }), forkedFrom: sessionPathParam, sessionPath: forkedPath };
		}

		// Case C: fork current target session at its latest leaf/position (default when no entryId given).
		// Prefer official navigate_tree to latest leaf when fork needs an entryId:
		// Actually official fork(entryId) with position "at" branches session at entryId, then replaces runtime session file.
		let targetEntryId: string | undefined;
		if (sessionFile) {
			try {
				const sm = SessionManager.open(sessionFile);
				const branch = sm.getBranch();
				const last = branch[branch.length - 1];
				if (last && typeof last.id === "string") targetEntryId = last.id;
			} catch { /* ignore */ }
		}
		if (!targetEntryId && activeSessionId) {

		}
		if (targetEntryId && activeSessionId) {
			try {
				const res = await entry.connection.fork(targetEntryId, { position: "at" });
				const newState = await entry.connection.getState().catch(() => undefined);
				return { ...res, forkedAtEntryId: targetEntryId, activeSessionId: newState?.activeSessionId ?? activeSessionId, sessionPath: newState?.sessionFile ?? entry.sessionFile };
			} catch {
				// Fall through to raw client command / SessionManager fallback.
			}
			try {
				const rawResult = unwrapDaemonData(
					await client.request({ type: "fork", activeSessionId, entryId: targetEntryId, position: "at" }, 60_000),
				);
				const newState = await entry.connection.getState().catch(() => undefined);
				return {
					...(isRecord(rawResult) ? rawResult : { result: rawResult }),
					forkedAtEntryId: targetEntryId,
					activeSessionId: newState?.activeSessionId ?? activeSessionId,
					sessionPath: newState?.sessionFile ?? entry.sessionFile,
				};
			} catch { /* fall through to file-level fork */ }
		}
		if (sessionFile) {
			const sessionDir = params.sessionDir ? String(params.sessionDir) : undefined;
			const targetCwd = cwdParam ?? SessionManager.open(sessionFile).getCwd();
			const forked = SessionManager.forkFrom(sessionFile, targetCwd, sessionDir);
			const forkedPath = forked.getSessionFile();
			const opened = await this.sessionOpen({ sessionPath: forkedPath });
			return { ...(isRecord(opened) ? opened : { result: opened }), forkedFrom: sessionFile, sessionPath: forkedPath };
		}
		throw new BridgeError("invalid_params", "session.fork could not resolve an active session or sessionPath to fork");
	}

	private async sessionWatch(params: Record<string, unknown>): Promise<unknown> {
		const sessionId = requireString(params.sessionId, "sessionId");
		// Reuse an attached entry if it matches by activeSessionId, persistent sessionId,
		// map key, or shared alias (e.g. entry.sessionId === sessionId).
		const existingEntry = this.findEntryByAnySessionId(sessionId);
		if (existingEntry) {
			this.closeWatchersForSession(sessionId);
			return { watching: true, sessionId, reusedPrimary: true };
		}
		const key = `watch:${sessionId}`;
		const prev = this.watchers.get(key);
		if (prev) {
			return { watching: true, sessionId, alreadyWatching: true };
		}
		if (!this.primary) throw new BridgeError("not_connected", "Connect to daemon before watching sessions");
		// Resolve persistent sessionId to activeSessionId if needed so watchSession attaches
		// to the right runtime and dedup comparisons use canonical activeSessionId.
		let targetActiveId = sessionId;
		try {
			const summaries = await this.listActiveSummaries(await this.ensureClient());
			const match = summaries.find((s) => s.activeSessionId === sessionId || s.sessionId === sessionId || s.rlmChildId === sessionId);
			if (match?.activeSessionId) targetActiveId = match.activeSessionId;
		} catch { /* keep raw sessionId */ }
		// Re-check after async lookup in case an entry or watcher was attached concurrently.
		const attachedNow = this.findEntryByAnySessionId(sessionId) ?? this.findEntryByAnySessionId(targetActiveId);
		if (attachedNow) {
			return { watching: true, sessionId, reusedPrimary: true };
		}
		if (this.watchers.has(key) || [...this.watchers.values()].some((w) => w.sessionId === targetActiveId)) {
			return { watching: true, sessionId, alreadyWatching: true };
		}
		const primary = this.primary;
		if (!primary) throw new BridgeError("not_connected", "Connect to daemon before watching sessions");
		const watcher = await primary.connection.watchSession(targetActiveId);
		if (!watcher) throw new BridgeError("session_not_found", `Cannot watch session ${sessionId}`);
		const canonicalId = targetActiveId;
		// Re-check after watchSession await so concurrent watch/attach calls never leak a duplicate watcher.
		if (this.findEntryByAnySessionId(sessionId) ?? this.findEntryByAnySessionId(canonicalId)) {
			if (watcher.close) void watcher.close().catch(() => undefined);
			return { watching: true, sessionId, reusedPrimary: true };
		}
		if (this.watchers.has(key) || [...this.watchers.values()].some((w) => w.sessionId === canonicalId)) {
			if (watcher.close) void watcher.close().catch(() => undefined);
			return { watching: true, sessionId, alreadyWatching: true };
		}
		// Give the watcher its own seen-sequence tracker so cross-connection duplicates drop.
		const dedupState: EventDedupState = { seenEventSequences: new Set<number>() };
		const unsubscribe = watcher.subscribe((event: AgentConnectionEvent) => {
			// If any attached entry now covers this session, skip watcher streaming events
			// and close the watcher so it cannot resume delivering later.
			const hasPrimarySub = this.findEntryByAnySessionId(sessionId) ?? this.findEntryByAnySessionId(canonicalId) ??
				Array.from(new Set(this.sessions.values())).some(
					(e) => e.active && (e.activeSessionId === sessionId || e.sessionId === sessionId || e.key === canonicalId),
				);
			if (hasPrimarySub && event.type !== "extension_ui_request") {
				const rec = this.watchers.get(key);
				if (rec) this.closeWatcherRecord(key, rec);
				return;
			}
			if (isDuplicateSessionEvent(dedupState, event)) return;
			if (event.type === "extension_ui_request") {
				this.push("extension_ui_request", { ...event.request, sessionId: canonicalId, watched: true }, canonicalId);
			} else if (event.type !== "session_resynced" && event.type !== "session_replaced") {
				// Never emit watched events under a persistent sessionId that differs from activeSessionId:
				// Rust routes by sessionId, and mismatched ids drop or misroute deltas.
				this.push("session.event", { ...event, watched: true }, canonicalId);
			}
		});
		this.watchers.set(key, {
			connectionId: key,
			sessionId: canonicalId,
			targetSessionId: sessionId,
			unsubscribe: () => {
				try { unsubscribe(); } catch { /* ignore */ }
			},
			close: watcher.close,
		});
		return { watching: true, sessionId };
	}

	private async sessionUnwatch(params: Record<string, unknown>): Promise<unknown> {
		const sessionId = requireString(params.sessionId, "sessionId");
		const key = `watch:${sessionId}`;
		const w = this.watchers.get(key);
		if (w) {
			this.watchers.delete(key);
			try { w.unsubscribe(); } catch { /* ignore */ }
			if (w.close) await w.close();
		}
		return { watching: false, sessionId };
	}

	private parseImages(params: Record<string, unknown>): ImageContent[] | undefined {
		if (!Array.isArray(params.images) || params.images.length === 0) return undefined;
		const images: ImageContent[] = [];
		for (const item of params.images) {
			if (!isRecord(item)) continue;
			const mimeType = String(item.mimeType ?? "image/png");
			const data = String(item.dataBase64 ?? item.data ?? "");
			if (data) images.push({ type: "image", mimeType, data } as ImageContent);
		}
		return images.length > 0 ? images : undefined;
	}

	private resolveSessionCreateAgentDir(): string | undefined {
		const desktopDir = desktopAgentDirForSocket(this.socketPath, process.env);
		if (desktopDir) return desktopDir;
		// When running in desktop mode against a non-desktop (Host) daemon, omit agentDir
		// so the Host daemon uses its own defaultSessionConfig.agentDir instead of Desktop's.
		if (isDesktopDaemonMode(process.env)) return undefined;
		return resolveDesktopAgentDir();
	}

	private resolveSessionCreateSessionDir(): string | undefined {
		const desktopDir = desktopAgentDirForSocket(this.socketPath, process.env);
		if (desktopDir) {
			return resolveIsolatedDesktopSessionDir({ ...process.env, PA_DAEMON_SOCKET: this.socketPath }) || joinPath(desktopDir, "sessions");
		}
		if (isDesktopDaemonMode(process.env)) return undefined;
		return resolveDesktopSessionDir();
	}

	private collectLaunchEnvForCurrentSocket(): Record<string, string> {
		return collectDaemonLaunchEnv(daemonEnvForSocket(this.socketPath, process.env));
	}

	private async ensureEntryStreaming(entry: SessionEntry): Promise<SessionEntry> {
		try { await entry.connection.flushBufferedSessionEvents?.(); } catch { /* ignore */ }
		return entry;
	}

	private async resolveEntryForPrompt(params: Record<string, unknown>): Promise<SessionEntry> {
		const ids = this.collectSessionTargetIds(params);
		const rawSid = ids[0] ?? params.sessionId ?? params.activeSessionId;
		try {
			return this.ensureEntryStreaming(this.requireEntry(rawSid));
		} catch (firstErr) {
			if (typeof rawSid !== "string" || !rawSid.trim()) throw firstErr;
			const sid = rawSid.trim();
			// Try to attach the target session on demand (e.g. subagent or child session not yet opened in GUI).
			try {
				await this.ensureDaemon(this.primaryCwd);
				const client = await this.ensureClient();
				const summaries = await this.listActiveSummaries(client);
				const idSet = new Set(ids);
				const match = summaries.find((s) => {
					const rec = s as unknown as Record<string, unknown>;
					return (
						(s.activeSessionId && idSet.has(s.activeSessionId)) ||
						(s.sessionId && idSet.has(s.sessionId)) ||
						(rec.id && typeof rec.id === "string" && idSet.has(rec.id)) ||
						(rec.childId && typeof rec.childId === "string" && idSet.has(rec.childId)) ||
						(rec.rlmChildId && typeof rec.rlmChildId === "string" && idSet.has(rec.rlmChildId)) ||
						(rec.agentId && typeof rec.agentId === "string" && idSet.has(rec.agentId))
					);
				});
				const targetActiveId = match?.activeSessionId || (match?.id && !match?.sessionFile ? match.id : undefined);
				if (targetActiveId) {
					const already = this.findEntryByAnySessionId(targetActiveId);
					if (already) {
						this.sessionAliases.set(sid, already);
						return this.ensureEntryStreaming(already);
					}
					const connection = await this.deps.attach(client, targetActiveId);
					const entry = this.registerSessionEntry(connection, targetActiveId);
					if (match?.sessionId) entry.sessionId = match.sessionId;
					this.indexSessionEntryAliases(entry);
					this.sessionAliases.set(sid, entry);
					this.closeWatchersForSession(targetActiveId, entry.sessionId, sid);
					return this.ensureEntryStreaming(entry);
				}
			} catch (attachErr) {
				if (attachErr instanceof BridgeError && attachErr.code === "session_not_found") throw attachErr;
			}
			throw new BridgeError(
				"session_not_found",
				`Session is not attached in gui-host: ${sid}. Use session.open or session.watch first.`,
			);
		}
	}

	private async promptSend(params: Record<string, unknown>): Promise<unknown> {
		const text = typeof params.text === "string" ? params.text : requireString(params.message, "text");
		if (!text.trim()) {
			throw new BridgeError("invalid_params", "prompt text must not be empty");
		}
		const images = this.parseImages(params);
		const entry = await this.resolveEntryForPrompt(params);
		const mode = resolveStreamingBehavior(params);
		const opts: { images?: ImageContent[]; streamingBehavior: "steer" | "followUp"; queueIfBusy: boolean } = {
			streamingBehavior: mode,
			queueIfBusy: typeof params.queueIfBusy === "boolean" ? params.queueIfBusy : true,
		};
		if (images) opts.images = images;
		const targetId = entry.activeSessionId ?? entry.key;
		// Propagate admission errors to the caller (never silently drop a rejected prompt).
		await entry.connection.prompt(text, opts);
		return {
			sent: true,
			sessionId: targetId,
			activeSessionId: targetId,
			streamingBehavior: mode,
		};
	}

	private async applyModel(entry: SessionEntry, modelRef: string): Promise<AgentConnectionModel> {
		const catalog = entry.connection.getModelCatalog ? await entry.connection.getModelCatalog() : undefined;
		const models = catalog?.models ?? (entry.connection.getAvailableModels ? await entry.connection.getAvailableModels() : []);
		const matched = findExactModelReferenceMatch(modelRef, models);
		if (matched) {
			return entry.connection.setModel(matched.provider, matched.id);
		}
		const { provider, modelId } = parseModelRef(modelRef);
		if (!provider) {
			throw new BridgeError("model_not_found", `Cannot resolve model reference "${modelRef}" to a provider/model`);
		}
		return entry.connection.setModel(provider, modelId);
	}

	private async modelSet(params: Record<string, unknown>): Promise<unknown> {
		let modelRef: string;
		if (typeof params.provider === "string" && params.provider && typeof (params.id ?? params.modelId) === "string") {
			modelRef = `${params.provider}/${String(params.id ?? params.modelId)}`;
		} else {
			modelRef = requireString(params.model ?? params.modelId, "model");
		}
		const entry = this.requireEntry(params.sessionId);
		const model = await this.applyModel(entry, modelRef);
		return { model };
	}

	private parseThinking(level: string): ThinkingLevel {
		const normalized = level.toLowerCase() as ThinkingLevel;
		if (!VALID_THINKING_LEVELS.includes(normalized)) {
			throw new BridgeError("invalid_params", `Invalid thinking level "${level}". Supported: ${VALID_THINKING_LEVELS.join(", ")}`);
		}
		return normalized;
	}

	private async thinkingSet(params: Record<string, unknown>): Promise<unknown> {
		const level = requireString(params.level ?? params.thinkingLevel, "level");
		const entry = this.requireEntry(params.sessionId);
		await entry.connection.setThinkingLevel(this.parseThinking(level));
		return { thinkingLevel: level.toLowerCase() };
	}

	private settingsStoreHooks() {
		return {
			refreshCatalog: async () => {
				const client = await this.ensureClient();
				const sid = this.primary?.activeSessionId;
				if (!sid) return;
				await client.request(
					{ type: "get_model_catalog", activeSessionId: sid } as { type: string },
					15_000,
				);
			},
		};
	}

	private async providersListDesktop(): Promise<Record<string, unknown>> {
		const result = await listProviders();
		return { ...result, settings: await readDesktopSettingsFromDisk() };
	}

	private async settingsGetDesktop(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const agentDir = resolveDesktopAgentDir();
		const scope = params.scope === "project" ? "project" : "global";
		const cwdParam = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : undefined;
		const resolvedCwd = cwdParam ? resolvePath(cwdParam) : this.primaryCwd;
		const filePath = scope === "project" ? joinPath(resolvedCwd, ".prime", "settings.json") : joinPath(agentDir, "settings.json");
		let settings: Record<string, unknown> = {};
		try {
			const { SettingsManager } = await import("../../coding-agent/src/core/settings-manager.js");
			const sm = SettingsManager.create(resolvedCwd, agentDir);
			settings = structuredClone(scope === "project" ? sm.getProjectSettings() : sm.getGlobalSettings()) as unknown as Record<string, unknown>;
		} catch {
			settings = {};
		}
		const raw = await readJsonRecord(filePath);
		if (Object.keys(raw).length > 0) settings = { ...settings, ...raw };

		const daemonInfo: Record<string, unknown> = { socket: this.socketPath, agentDir };
		try {
			const client = await raceWithTimeout(this.ensureClient(), 4000, "timeout");
			const sid = this.primary?.activeSessionId;
			if (sid) {
				const stRes = await client.request({ type: "get_connection_state", activeSessionId: sid } as { type: string }, 4000).catch(() => undefined);
				if (stRes?.success && isRecord(stRes.data)) {
					for (const k of ["thinkingLevel", "steeringMode", "followUpMode", "autoCompactionEnabled"]) {
						if (stRes.data[k] !== undefined) daemonInfo[k] = stRes.data[k];
					}
				}
			}
		} catch { /* daemon fields optional when disconnected */ }
		return { settings, path: filePath, scope, daemon: daemonInfo };
	}

	private async settingsSetDesktop(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const key = requireString(params.key, "key");
		const value = params.value;
		const scope = params.scope === "project" ? "project" : "global";
		const agentDir = resolveDesktopAgentDir();
		const cwdParam = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : undefined;
		const resolvedCwd = cwdParam ? resolvePath(cwdParam) : this.primaryCwd;
		const filePath = scope === "project" ? joinPath(resolvedCwd, ".prime", "settings.json") : joinPath(agentDir, "settings.json");
		const effectiveKey = key === "retryEnabled" ? "retry.enabled" : key;
		await withSettingsWriteLock(async () => {
			const current = await readJsonRecord(filePath);
			setByDotPathSafe(current, effectiveKey, value);
			await writeJsonAtomic(filePath, current);
		});

		const runtimeApplied: string[] = [];
		const appliedErrors: string[] = [];
		try {
			const client = await this.ensureClient();
			const sid = this.primary?.activeSessionId;
			if (sid) {
				const sendCmd = async (type: string, extra: Record<string, unknown>) => {
					const r = await client.request({ type, activeSessionId: sid, ...extra } as { type: string }, 10_000);
					if (!r.success) throw new Error(r.error ?? `${type} failed`);
					runtimeApplied.push(type);
				};
				if (effectiveKey === "steeringMode" && (value === "all" || value === "one-at-a-time")) {
					await sendCmd("set_steering_mode", { mode: value }).catch((e) => appliedErrors.push(String(e)));
				} else if (effectiveKey === "followUpMode" && (value === "all" || value === "one-at-a-time")) {
					await sendCmd("set_follow_up_mode", { mode: value }).catch((e) => appliedErrors.push(String(e)));
				} else if ((effectiveKey === "compaction.enabled" || effectiveKey === "autoCompactionEnabled") && typeof value === "boolean") {
					await sendCmd("set_auto_compaction", { enabled: value }).catch((e) => appliedErrors.push(String(e)));
				} else if (effectiveKey === "defaultThinkingLevel" && typeof value === "string") {
					await sendCmd("set_thinking_level", { level: value }).catch((e) => appliedErrors.push(String(e)));
				}
			}
		} catch { /* offline save is fine */ }
		return { saved: true, key, value, scope, path: filePath, runtimeApplied, ...(appliedErrors.length ? { runtimeErrors: appliedErrors } : {}) };
	}

	private async modelsList(): Promise<unknown> {
		const entry = this.requireEntry(undefined);
		if (entry.connection.getModelCatalog) return entry.connection.getModelCatalog();
		if (entry.connection.getAvailableModels) return { models: await entry.connection.getAvailableModels() };
		return { models: [] };
	}

	private async slashExecute(params: Record<string, unknown>): Promise<unknown> {
		const rawCommand = requireString(params.command, "command").trim();
		const cleanInput = rawCommand.startsWith("/") ? rawCommand : `/${rawCommand}`;
		const spaceIdx = cleanInput.search(/\s/);
		const rawName = spaceIdx === -1 ? cleanInput.slice(1) : cleanInput.slice(1, spaceIdx);
		const inlineArgs = spaceIdx === -1 ? "" : cleanInput.slice(spaceIdx).trim();
		const argsStr = params.args !== undefined ? (typeof params.args === "string" ? params.args : JSON.stringify(params.args)) : inlineArgs;
		const name = resolveBuiltinSlashCommandName(rawName);
		const entry = this.requireEntry(params.sessionId);
		const slashPromptOpts = { streamingBehavior: resolveStreamingBehavior(params), queueIfBusy: true } as const;

		// Session-owned commands that the runtime natively executes via prompt.
		if (name === "goal" || name === "autonomous") {
			await entry.connection.prompt(`/${name}${argsStr ? ` ${argsStr}` : ""}`, slashPromptOpts);
			return { handled: "prompt", command: name, sent: `/${name}${argsStr ? ` ${argsStr}` : ""}` };
		}

		switch (name) {
			case "compact":
				return { handled: "rpc", command: name, result: await entry.connection.compact(argsStr || undefined) };
			case "refine": {
				if (entry.connection.refine) {
					const opts = parseRefineCommandOptions(argsStr);
					return { handled: "rpc", command: name, result: await entry.connection.refine(opts) };
				}
				await entry.connection.prompt(`/refine${argsStr ? ` ${argsStr}` : ""}`, slashPromptOpts);
				return { handled: "prompt", command: name };
			}
			case "model": {
				if (!argsStr) {
					return { handled: "rpc", command: name, result: await this.modelsList() };
				}
				return { handled: "rpc", command: name, result: await this.modelSet({ model: argsStr, sessionId: params.sessionId }) };
			}
			case "effort":
			case "thinking": {
				if (!argsStr) {
					const st = await entry.connection.getState();
					return { handled: "rpc", command: "effort", result: { thinkingLevel: st.thinkingLevel, available: st.availableThinkingLevels } };
				}
				return { handled: "rpc", command: name, result: await this.thinkingSet({ level: argsStr, sessionId: params.sessionId }) };
			}
			case "new":
			case "clear":
				return { handled: "rpc", command: "new", result: await entry.connection.newSession() };
			case "fork":
				if (!argsStr && !params.entryId) throw new BridgeError("invalid_params", "/fork requires an entry id or session path");
				if (argsStr && argsStr.endsWith(".jsonl")) {
					return { handled: "rpc", command: "fork", result: await this.sessionFork({ sessionPath: argsStr }) };
				}
				return { handled: "rpc", command: "fork", result: await entry.connection.fork(argsStr) };
			case "resume": {
				if (!argsStr) return { handled: "rpc", command: "resume", result: await this.hub.handle("sessions.list", {}) };
				return { handled: "rpc", command: "resume", result: await this.sessionOpen({ sessionPath: argsStr }) };
			}
			case "name":
			case "rename":
				if (!argsStr) return { handled: "rpc", command: "name", result: { name: (await entry.connection.getState()).sessionName } };
				await entry.connection.setSessionName(argsStr);
				return { handled: "rpc", command: "name", result: { name: argsStr } };
			case "export": {
				if (argsStr.endsWith(".jsonl")) {
					return { handled: "rpc", command: "export", result: { path: await entry.connection.exportToJsonl(argsStr) } };
				}
				return { handled: "rpc", command: "export", result: { path: await entry.connection.exportToHtml(argsStr || undefined) } };
			}
			case "import":
				return { handled: "rpc", command: "import", result: await entry.connection.importFromJsonl(argsStr) };
			case "reload":
				await entry.connection.reload();
				return { handled: "rpc", command: "reload", result: { reloaded: true } };
			case "session":
			case "context":
			case "usage":
				return {
					handled: "rpc",
					command: name,
					result: {
						state: await entry.connection.getState(),
						...(entry.connection.getSessionStats ? { stats: await entry.connection.getSessionStats() } : {}),
					},
				};
			case "rlm-max-depth": {
				const tokens = argsStr.split(/\s+/).filter(Boolean);
				const depth = Number(tokens[0]);
				if (!Number.isInteger(depth)) throw new BridgeError("invalid_params", "/rlm-max-depth requires an integer");
				return { handled: "rpc", command: name, result: await entry.connection.setRlmMaxDepth(depth, { global: tokens.includes("--global") }) };
			}
			case "btw":
			case "side": {
				if (!argsStr) throw new BridgeError("invalid_params", "/btw requires a question");
				await entry.connection.startSideQuestion(`side-${Date.now()}`, argsStr);
				return { handled: "rpc", command: "btw", started: true };
			}
			case "tier":
				if (!entry.connection.setServiceTier || !argsStr) {
					throw new BridgeError("unsupported_command", `Slash command /${name} cannot be executed headlessly with current arguments`);
				}
				await entry.connection.setServiceTier(argsStr as "default" | "flex" | "priority" | "auto");
				return { handled: "rpc", command: "tier", result: { serviceTier: argsStr } };
			default: {
				// Check if it is an extension/prompt/skill command returned by getCommands.
				const commands = entry.connection.getCommands ? ((await entry.connection.getCommands()) as { name: string }[]) : [];
				const isExtensionCmd = Array.isArray(commands) && commands.some((c) => c.name === rawName || c.name === name);
				if (isExtensionCmd) {
					await entry.connection.prompt(`/${name}${argsStr ? ` ${argsStr}` : ""}`, slashPromptOpts);
					return { handled: "prompt", command: name };
				}
				// UI-only commands (settings, theme, scoped-models, share, copy, quit, etc.):
				throw new BridgeError("unsupported_command", `Slash command /${name} is UI-only or not supported over the bridge`);
			}
		}
	}

	private readonly kernelHydrated = new WeakSet<DirectReplKernel>();

	private getKernelFor(entry: SessionEntry): DirectReplKernel {
		if (!entry.kernel) {
			entry.kernel = this.deps.createKernel({ cwd: entry.cwd ?? this.primaryCwd });
		}
		return entry.kernel;
	}

	private async ensureFallbackKernelReady(entry: SessionEntry): Promise<DirectReplKernel> {
		const kernel = this.getKernelFor(entry);
		await kernel.start();
		if (!this.kernelHydrated.has(kernel)) {
			this.kernelHydrated.add(kernel);
			const candidateSnaps = entry.sessionFile
				? [
					joinPath(dirname(entry.sessionFile), "..", "..", "session-artifacts", entry.sessionId ?? "", "kernel-state.dill"),
					joinPath(dirname(entry.sessionFile), "..", "session-artifacts", entry.sessionId ?? "", "kernel-state.dill"),
				]
				: [];
			const snapPath = candidateSnaps.find((p) => existsSync(p));
			if (snapPath && existsSync(snapPath)) {
				try {
					await kernel.restore(snapPath);
				} catch {
					// Best-effort namespace hydration from last persisted snapshot.
				}
			}
		}
		return kernel;
	}


	private normalizeDaemonExecuteResult(data: unknown, durationMs: number): Omit<RawCodeRun, "kernelSource"> {
		let rec: Record<string, unknown> = isRecord(data) ? data : {};
		// Allow daemon to wrap ExecuteResult under result or execution key.
		if (isRecord(rec.result) && ("stdout" in rec.result || "status" in rec.result)) {
			rec = rec.result;
		} else if (isRecord(rec.execution)) {
			rec = rec.execution;
		}
		const stdout = typeof rec.stdout === "string" ? rec.stdout : "";
		const stderr = typeof rec.stderr === "string" ? rec.stderr : "";
		const resultRepr =
			typeof rec.result === "string" ? rec.result : typeof rec.resultRepr === "string" ? rec.resultRepr : undefined;
		let error: string | undefined;
		if (typeof rec.error === "string") {
			error = rec.error;
		} else if (isRecord(rec.error)) {
			const tb = Array.isArray(rec.error.traceback)
				? rec.error.traceback.filter((x): x is string => typeof x === "string").join("\n")
				: "";
			const ename = typeof rec.error.ename === "string" ? rec.error.ename : "Error";
			const evalue = typeof rec.error.evalue === "string" ? rec.error.evalue : "";
			error = tb || `${ename}: ${evalue}`;
		} else if (rec.status === "error" || rec.status === "aborted") {
			error = rec.status === "aborted" ? "Aborted" : "Python execution failed";
		}
		const images: { mimeType: string; dataBase64: string; path?: string }[] = [];
		const inspectPayloads: Array<{ data: string; path?: string }> = [];
		if (Array.isArray(rec.attachments)) {
			for (const a of rec.attachments) {
				if (!isRecord(a)) continue;
				const b64 = typeof a.data === "string" ? a.data : typeof a.dataBase64 === "string" ? a.dataBase64 : undefined;
				if (a.mimeType === INSPECT_TRANSPORT_MIME && b64) {
					inspectPayloads.push({ data: b64, ...(typeof a.path === "string" ? { path: a.path } : {}) });
					continue;
				}
				if (b64 && typeof a.mimeType === "string") {
					images.push({
						mimeType: a.mimeType,
						dataBase64: b64,
						...(typeof a.path === "string" ? { path: a.path } : {}),
					});
				}
			}
		}
		return {
			stdout,
			stderr,
			...(resultRepr !== undefined ? { resultRepr } : {}),
			...(inspectPayloads.length > 0 ? { inspectPayloads } : {}),
			...(images.length > 0 ? { images } : {}),
			durationMs: typeof rec.durationMs === "number" ? rec.durationMs : durationMs,
			...(error !== undefined ? { error } : {}),
		};
	}

	private isUnknownCommandFailure(response: { success: boolean; error?: string }): boolean {
		if (response.success) return false;
		return DaemonBridge.isUnsupportedDaemonCommandMessage(response.error ?? "");
	}

	private static isUnsupportedDaemonCommandMessage(msg: string): boolean {
		return /unknown\s+(daemon\s+)?command|unrecognized\s+command|unsupported\s+(command|type)|command\s+(type\s+)?not\s+(supported|recognized)|not\s+support.*execute_python|execute_python.*not\s+support/i.test(msg);
	}

	/**
	 * Execute Python code with priority on the target agent's real kernel via
	 * daemon command `execute_python`. Falls back to an isolated gui-host rlm.repl
	 * kernel only when the daemon does not implement `execute_python`.
	 */
	private async runCode(
		entry: SessionEntry,
		code: string,
		timeoutMs = 60_000,
		silent = false,
	): Promise<RawCodeRun> {
		if (entry.daemonPythonSupported !== false) {
			const client = await this.ensureClient();
			if (!entry.activeSessionId) {
				throw new BridgeError("session_not_found", "Target session has no activeSessionId");
			}
			const startedAt = Date.now();
			try {
				const response = await client.request(
					{
						type: "execute_python",
						activeSessionId: entry.activeSessionId,
						code,
						silent: true,
					},
					timeoutMs,
				);
				if (response.success) {
					entry.daemonPythonSupported = true;
					const norm = this.normalizeDaemonExecuteResult(response.data, Date.now() - startedAt);
					return {
						...norm,
						kernelSource: "daemon",
					};
				}
				if (this.isUnknownCommandFailure(response)) {
					entry.daemonPythonSupported = false;
					this.push("python.kernel_source_changed", { kernelSource: "fallback-isolated" }, entry.activeSessionId);
				} else {
					throw new BridgeError("daemon_error", response.error ?? "execute_python failed");
				}
			} catch (error) {
				// Only fall back on unknown-command rejections (or capability errors), not execution bugs.
				if (error instanceof BridgeError && error.code === "daemon_error" && !DaemonBridge.isUnsupportedDaemonCommandMessage(error.message)) {
					throw error;
				}
				const msg = error instanceof Error ? error.message : String(error);
				if (
					(isRecord(error) && typeof error.name === "string" && /CapabilityUnavailable/.test(error.name)) ||
					DaemonBridge.isUnsupportedDaemonCommandMessage(msg)
				) {
					entry.daemonPythonSupported = false;
					this.push("python.kernel_source_changed", { kernelSource: "fallback-isolated" }, entry.activeSessionId);
				} else {
					throw error;
				}
			}
		}
		const kernel = await this.ensureFallbackKernelReady(entry);
		const res = await kernel.execute(code, timeoutMs);
		const inspectPayloads: Array<{ data: string; path?: string }> = [];
		for (const display of res.displays) {
			const raw = display[INSPECT_TRANSPORT_MIME];
			if (isRecord(raw) && typeof raw.data === "string") {
				inspectPayloads.push({ data: raw.data, ...(typeof raw.path === "string" ? { path: raw.path } : {}) });
			}
		}
		return {
			stdout: res.stdout,
			stderr: res.stderr,
			...(res.resultRepr !== undefined && !silent ? { resultRepr: res.resultRepr } : {}),
			...(inspectPayloads.length > 0 ? { inspectPayloads } : {}),
			...(res.images.length > 0 ? { images: res.images } : {}),
			durationMs: res.durationMs,
			...(res.error ? { error: res.error } : {}),
			kernelSource: "fallback-isolated",
		};
	}

	private decodeInspectPayload(item: { data: string; path?: string }): string | undefined {
		const buf = Buffer.from(item.data, "base64");
		if (item.path === "__pa_compressed_zlib_b64__") {
			return inflateSync(buf).toString("utf8");
		}
		return buf.toString("utf8");
	}

	private extractJsonFromRun(run: { stdout: string; resultRepr?: string; error?: string; kernelSource: string; inspectPayloads?: Array<{ data: string; path?: string }> }): unknown {
		if (run.error) {
			return { error: run.error, kernelSource: run.kernelSource };
		}
		// 1. Transport via inspect attachment display events (immune to 64 KiB stdout cap).
		const payloads = run.inspectPayloads ?? [];
		if (payloads.length === 1 && !payloads[0]!.path?.startsWith("__pa_chunk__:")) {
			const text = this.decodeInspectPayload(payloads[0]!);
			if (text !== undefined) return JSON.parse(text);
		} else if (payloads.length > 1) {
			const chunks = new Map<number, string>();
			let total = 0;
			for (const p of payloads) {
				const m = p.path ? /^__pa_chunk__:(\d+):(\d+)$/.exec(p.path) : null;
				if (m) {
					chunks.set(Number(m[1]), p.data);
					total = Number(m[2]);
				}
			}
			if (total > 0 && chunks.size === total) {
				const ordered = Array.from({ length: total }, (_, i) => chunks.get(i) ?? "").join("");
				const text = this.decodeInspectPayload({ data: ordered, path: "__pa_compressed_zlib_b64__" });
				if (text !== undefined) return JSON.parse(text);
			}
		}
		// 2. Legacy __PA_JSON_BEGIN__ ... __PA_JSON_END__ markers in stdout.
		const match = run.stdout.match(/__PA_JSON_BEGIN__([\s\S]*?)__PA_JSON_END__/);
		if (match && match[1] !== undefined) {
			return JSON.parse(match[1]);
		}
		// 3. Short base64-line fallback written to stdout (not truncated if complete).
		const beginM = run.stdout.match(/__PA_B64_BEGIN__(\d+)\r?\n([\s\S]*?)__PA_B64_END__/);
		if (beginM && beginM[2] !== undefined) {
			const expected = Number(beginM[1]);
			const parts = [...beginM[2].matchAll(/__PA_B64_PART__([^\r\n]*)/g)].map((x) => x[1] ?? "");
			if (parts.length === expected) {
				return JSON.parse(Buffer.from(parts.join(""), "base64").toString("utf8"));
			}
		}
		throw new BridgeError("python_error", `Missing JSON markers in kernel output: ${run.stdout.slice(0, 300)}`);
	}

	private async pythonExec(params: Record<string, unknown>): Promise<PythonExecResult & { kernelSource: string }> {
		const code = requireString(params.code, "code");
		const entry = await this.resolveEntryForInspect(params);
		const run = await this.runCode(
			entry,
			code,
			typeof params.timeoutMs === "number" ? params.timeoutMs : 60_000,
			params.silent === true,
		);
		return {
			stdout: run.stdout,
			stderr: run.stderr,
			...(run.resultRepr !== undefined ? { result: run.resultRepr, resultRepr: run.resultRepr } : {}),
			...(run.images && run.images.length > 0 ? { images: run.images.map(({ mimeType, dataBase64, path }) => ({ mimeType, dataBase64, ...(path ? { path } : {}) })) } : {}),
			durationMs: run.durationMs,
			...(run.error ? { error: run.error } : {}),
			kernelSource: run.kernelSource,
		};
	}

	private async inspectList(params: Record<string, unknown>): Promise<unknown> {
		const entry = await this.resolveEntryForInspect(params);
		let raw: unknown;
		let kernelSource = "daemon";
		let run: RawCodeRun | undefined;
		try {
			run = await this.runCode(entry, buildInspectListCode(), 30_000, true);
			kernelSource = run.kernelSource;
			if (run.error) return { variables: [], error: run.error, kernelSource: run.kernelSource };
			raw = this.extractJsonFromRun(run);
		} catch (firstErr) {
			// Safety net when the target runtime cannot emit attachments and the namespace exceeds
			// the 64 KiB stdout cap: fetch compact pages via python.exec-sized slices (<32 KiB/page).
			kernelSource = run?.kernelSource ?? "daemon";
			const paged = await this.inspectListPagedViaStdout(entry).catch(() => undefined);
			if (paged) {
				raw = paged;
			} else if (firstErr instanceof BridgeError) {
				throw firstErr;
			} else {
				throw new BridgeError("python_error", firstErr instanceof Error ? firstErr.message : String(firstErr));
			}
		}
		const list = Array.isArray(raw)
			? (raw as { name: string; type: string; reprPreview: string; shape?: string; kind?: string }[])
			: [];
		const prev = entry.lastNamespaceSnapshot ?? {};
		const next: Record<string, { type: string; reprPreview: string }> = {};
		const enriched = list.map((item) => {
			next[item.name] = { type: item.type, reprPreview: item.reprPreview };
			const old = prev[item.name];
			return {
				...item,
				added: !old,
				modified: Boolean(old && (old.type !== item.type || old.reprPreview !== item.reprPreview)),
			};
		});
		entry.lastNamespaceSnapshot = next;
		return { variables: enriched, kernelSource };
	}

	private async inspectListPagedViaStdout(entry: SessionEntry): Promise<unknown[] | undefined> {
		const pageSize = 48;
		const maxPages = 32;
		const out: unknown[] = [];
		for (let page = 0; page < maxPages; page++) {
			const code = `import json as __pa_j
def __pa_pg__():
    _ns = dict(globals())
    _keys = [k for k in sorted(_ns) if not k.startswith("_") and k not in ("In","Out","get_ipython","exit","quit","open","rlm","mcp","bash","asyncio")]
    _items = []
    for _k in _keys[${page * pageSize}:${(page + 1) * pageSize}]:
        _v = _ns[_k]
        _mod = getattr(type(_v), "__module__", "") or ""
        _typ = type(_v).__name__
        try:
            _r = repr(_v)
        except Exception:
            _r = "<repr error>"
        if len(_r) > 200: _r = _r[:200] + "..."
        _items.append({"name": _k, "type": f"{_mod}.{_typ}" if _mod and _mod != "builtins" else _typ, "reprPreview": _r})
    return __pa_j.dumps({"total": len(_keys), "variables": _items}, ensure_ascii=False)
print("__PA_JSON_BEGIN__" + __pa_pg__() + "__PA_JSON_END__")`;
			const r = await this.runCode(entry, code, 30_000, true);
			if (r.error) return undefined;
			const m = r.stdout.match(/__PA_JSON_BEGIN__([\s\S]*?)__PA_JSON_END__/);
			if (!m || m[1] === undefined) return undefined;
			const parsed = JSON.parse(m[1]) as { total?: number; variables?: unknown[] };
			if (!Array.isArray(parsed.variables) || parsed.variables.length === 0) break;
			out.push(...parsed.variables);
			if (out.length >= (parsed.total ?? out.length) || parsed.variables.length < pageSize) break;
		}
		return out;
	}

	private async inspectEval(params: Record<string, unknown>): Promise<unknown> {
		const p = params as InspectEvalParams;
		const entry = await this.resolveEntryForInspect(params);
		const expr = p.expr ?? p.name;
		if (!expr) throw new BridgeError("invalid_params", "inspect.eval requires expr or name");
		const run = await this.runCode(entry, buildInspectDetailCode(expr), 30_000, true);
		if (run.error) return { error: run.error, kernelSource: run.kernelSource };
		const raw = this.extractJsonFromRun(run);
		return isRecord(raw) ? { ...raw, kernelSource: run.kernelSource } : { value: raw, kernelSource: run.kernelSource };
	}

	private async inspectAssign(params: Record<string, unknown>): Promise<unknown> {
		const p = params as InspectAssignParams;
		const entry = await this.resolveEntryForInspect(params);
		const name = p.name ? requireString(p.name, "name") : undefined;
		if (!name && !p.code) throw new BridgeError("invalid_params", "inspect.assign requires name (with value) or code");
		if (name && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) {
			throw new BridgeError("invalid_params", "name must be a valid Python identifier");
		}
		const code = p.code
			? p.code
			: `${name} = __import__("json").loads(${JSON.stringify(JSON.stringify(p.value ?? null))})`;
		const run = await this.runCode(entry, code, 30_000, true);
		return { ok: !run.error, ...(run.error ? { error: run.error } : {}), name, kernelSource: run.kernelSource };
	}

	private async inspectDelete(params: Record<string, unknown>): Promise<unknown> {
		const p = params as InspectDeleteParams;
		const entry = await this.resolveEntryForInspect(params);
		const name = requireString(p.name, "name");
		if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) {
			throw new BridgeError("invalid_params", "name must be a valid Python identifier");
		}
		const run = await this.runCode(entry, `globals().pop(${JSON.stringify(name)}, None)`, 15_000, true);
		return { ok: !run.error, ...(run.error ? { error: run.error } : {}), name, kernelSource: run.kernelSource };
	}

	private async resolveTargetActiveSessionId(params: Record<string, unknown>): Promise<string> {
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();
		const sessionPath = typeof params.sessionPath === "string" && params.sessionPath.trim() ? params.sessionPath.trim() : undefined;
		const sidParam = (typeof params.activeSessionId === "string" && params.activeSessionId.trim() ? params.activeSessionId.trim() : undefined)
			?? (typeof params.sessionId === "string" && params.sessionId.trim() ? params.sessionId.trim() : undefined)
			?? (typeof params.rlmChildId === "string" && params.rlmChildId.trim() ? params.rlmChildId.trim() : undefined)
			?? (typeof params.agentId === "string" && params.agentId.trim() ? params.agentId.trim() : undefined);
		const explicitTarget = Boolean(sessionPath || sidParam);
		const active = await this.listActiveSummaries(client);
		const looksLikePath = (value: string) => value.includes("/") || value.includes("\\");
		const matchesSummaryTarget = (s: SessionSummary, target: string): boolean => {
			const rec = s as unknown as Record<string, unknown>;
			if (
				s.activeSessionId === target ||
				s.sessionId === target ||
				s.id === target ||
				s.rlmChildId === target ||
				(typeof rec.childId === "string" && rec.childId === target) ||
				(typeof rec.agentId === "string" && rec.agentId === target)
			) {
				return true;
			}
			if (s.sessionFile) {
				if (s.sessionFile === target) return true;
				if (looksLikePath(target) && canonicalPath(s.sessionFile) === canonicalPath(target)) return true;
			}
			return false;
		};
		if (sidParam && !sessionPath) {
			const hit = active.find((s) => matchesSummaryTarget(s, sidParam));
			if (hit?.activeSessionId) return hit.activeSessionId;
		}
		if (sessionPath) {
			const resolvedSessionPath = resolveRealPathWithFallback(sessionPath);
			const canon = canonicalPath(sessionPath);
			const found = active.find((s) => s.sessionFile && canonicalPath(s.sessionFile) === canon && s.activeSessionId);
			if (found?.activeSessionId) return found.activeSessionId;
			const paramCwd = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : undefined;
			// Preserve original workspace cwd from the session header; never overwrite with primaryCwd.
			const originalCwd = this.readSessionOriginalCwd(resolvedSessionPath) ?? paramCwd;
			const createAgentDir = this.resolveSessionCreateAgentDir();
			const created = unwrapDaemonData(
				await client.request({
					type: "create",
					sessionPath: resolvedSessionPath,
					config: {
						...(originalCwd ? { cwd: originalCwd } : {}),
						...(createAgentDir ? { agentDir: createAgentDir } : {}),
						executionMode: "interactive",
					},
					env: collectDaemonClientEnv(),
					launchEnv: this.collectLaunchEnvForCurrentSocket(),
					lifecycle: "resident",
				}, 60_000),
			) as SessionSummary;
			if (created.activeSessionId) return created.activeSessionId;
		}
		if (sidParam) {
			const attached = this.findEntryByAnySessionId(sidParam);
			if (attached?.activeSessionId) return attached.activeSessionId;
			for (const entry of new Set(this.sessions.values())) {
				if (!entry.active || !entry.activeSessionId) continue;
				if (
					entry.activeSessionId === sidParam ||
					entry.sessionId === sidParam ||
					entry.key === sidParam ||
					(entry.sessionFile && (entry.sessionFile === sidParam || (looksLikePath(sidParam) && canonicalPath(entry.sessionFile) === canonicalPath(sidParam))))
				) {
					return entry.activeSessionId;
				}
			}
			const found = active.find((s) => matchesSummaryTarget(s, sidParam));
			if (found?.activeSessionId) return found.activeSessionId;
		}
		if (explicitTarget) {
			throw new BridgeError(
				"session_not_found",
				`Target session ${sidParam ?? sessionPath} was not found on the connected daemon.`,
			);
		}
		if (this.primary?.activeSessionId) return this.primary.activeSessionId;
		if (active.length > 0 && active[0]?.activeSessionId) return active[0].activeSessionId;
		throw new BridgeError("not_connected", "No active session available. Call daemon.start or daemon.connect first.");
	}

	private findAttachedEntryByActiveId(activeSessionId: string): SessionEntry | undefined {
		return this.findEntryByAnySessionId(activeSessionId);
	}

	private normalizeImageAttachment(raw: unknown): Record<string, unknown> | undefined {
		if (!isRecord(raw)) return undefined;
		const dataBase64 = typeof raw.dataBase64 === "string" ? raw.dataBase64
			: typeof raw.data === "string" ? raw.data
			: typeof raw.base64 === "string" ? raw.base64 : undefined;
		const mimeType = typeof raw.mimeType === "string" ? raw.mimeType
			: typeof raw.mediaType === "string" ? raw.mediaType : "image/png";
		const out: Record<string, unknown> = { mimeType };
		if (dataBase64) out.dataBase64 = dataBase64;
		if (typeof raw.path === "string") out.path = raw.path;
		if (dataBase64 || typeof raw.path === "string") return out;
		return undefined;
	}

	private normalizeHistoryMessage(raw: unknown): Record<string, unknown> {
		if (!isRecord(raw)) return { role: "unknown", content: raw, value: raw };
		const details = isRecord(raw.details) ? raw.details : undefined;
		const content = raw.content;
		const images: Record<string, unknown>[] = [];
		const textParts: string[] = [];
		const thinkingParts: string[] = [];
		const toolCalls: Record<string, unknown>[] = [];

		if (typeof content === "string") {
			textParts.push(content);
		} else if (Array.isArray(content)) {
			for (const block of content) {
				if (typeof block === "string") {
					textParts.push(block);
				} else if (isRecord(block)) {
					if (block.type === "text" && typeof block.text === "string") textParts.push(block.text);
					else if (block.type === "thinking" && typeof block.thinking === "string") thinkingParts.push(block.thinking);
					else if (block.type === "image" || block.type === "image_url") {
						const img = this.normalizeImageAttachment(block.type === "image_url" && isRecord(block.image_url) ? { ...block.image_url, data: typeof block.image_url.url === "string" ? block.image_url.url.split(",")[1] : undefined, mimeType: "image/png" } : block);
						if (img) images.push(img);
					} else if (block.type === "toolCall" || block.type === "tool_call") {
						toolCalls.push(block);
					}
				}
			}
		}

		// Attachments from Python tool details (base64 images) - never drop them.
		if (details && Array.isArray(details.attachments)) {
			for (const att of details.attachments) {
				const img = this.normalizeImageAttachment(att);
				if (img) images.push(img);
			}
		}

		const stdout = details && typeof details.stdout === "string" ? details.stdout : undefined;
		const stderr = details && typeof details.stderr === "string" ? details.stderr : undefined;
		const result = details && typeof details.result === "string" ? details.result : undefined;
		const durationMs = details && typeof details.durationMs === "number" ? details.durationMs : undefined;
		const diffs = details && Array.isArray(details.diffs) ? details.diffs : undefined;
		const sentAgentMessages = details && Array.isArray(details.sentAgentMessages)
			? details.sentAgentMessages
			: (Array.isArray(raw.sentAgentMessages) ? raw.sentAgentMessages : undefined);

		const role = typeof raw.role === "string" ? raw.role : "unknown";
		const isAgentMsg = raw.customType === "agent_message" || role === "custom" && isRecord(raw.details) && typeof raw.details.message === "string" && isRecord(raw.details.from);

		return {
			...raw,
			...(details !== undefined ? { details } : {}),
			text: textParts.join("\n"),
			...(thinkingParts.length > 0 ? { thinking: thinkingParts.join("\n") } : {}),
			images,
			...(toolCalls.length > 0 ? { toolCalls } : {}),
			...(stdout !== undefined ? { stdout } : {}),
			...(stderr !== undefined ? { stderr } : {}),
			...(result !== undefined ? { result } : {}),
			...(durationMs !== undefined ? { durationMs } : {}),
			...(diffs !== undefined ? { diffs } : {}),
			...(sentAgentMessages !== undefined ? { sentAgentMessages } : {}),
			isAgentMessage: Boolean(isAgentMsg),
		};
	}

	private async sessionHistory(params: Record<string, unknown>): Promise<unknown> {
		const activeSessionId = await this.resolveTargetActiveSessionId(params);
		const client = await this.ensureClient();
		let rawMessages: unknown[] = [];
		let usedFallback = false;

		try {
			const res = await client.request({ type: "get_messages", activeSessionId }, 60_000);
			const data = unwrapDaemonData(res);
			rawMessages = isRecord(data) && Array.isArray(data.messages) ? data.messages : Array.isArray(data) ? data : [];
		} catch (err) {
			const entry = this.findAttachedEntryByActiveId(activeSessionId);
			if (!entry?.connection.getMessages) throw err;
			usedFallback = true;
			const got = await entry.connection.getMessages();
			rawMessages = Array.isArray(got) ? got : (isRecord(got) && Array.isArray(got.messages) ? got.messages : []);
		}

		const normalized = rawMessages.map((m) => this.normalizeHistoryMessage(m));
		const limit = typeof params.limit === "number" && params.limit > 0 ? Math.floor(params.limit) : undefined;
		const sliced = limit !== undefined ? normalized.slice(-limit) : normalized;
		return {
			messages: sliced,
			activeSessionId,
			totalCount: normalized.length,
			...(limit !== undefined ? { limit } : {}),
			...(usedFallback ? { source: "connection" } : {}),
		};
	}

	private async sessionStats(params: Record<string, unknown>): Promise<unknown> {
		const activeSessionId = await this.resolveTargetActiveSessionId(params);
		const client = await this.ensureClient();
		let stats: Record<string, unknown> = {};
		try {
			const sData = unwrapDaemonData(await client.request({ type: "get_session_stats", activeSessionId }, 30_000));
			if (isRecord(sData)) stats = sData;
		} catch { /* fall back to connection stats below */ }

		let state: AgentConnectionState | undefined;
		const entry = this.findAttachedEntryByActiveId(activeSessionId);
		try {
			if (entry) {
				state = await entry.connection.getState();
			} else {
				const rawState = unwrapDaemonData(await client.request({ type: "get_connection_state", activeSessionId }, 30_000));
				if (isRecord(rawState)) state = rawState as unknown as AgentConnectionState;
			}
		} catch {
			// State may be unavailable during compaction/replacement; use stats only.
		}

		if (Object.keys(stats).length === 0 && entry?.connection.getSessionStats) {
			try {
				const sData = await entry.connection.getSessionStats();
				if (isRecord(sData)) stats = sData;
			} catch { /* keep empty stats */ }
		}

		// Context occupancy is window-scoped and distinct from cumulative session billing tokens.
		// Merge partial contextUsage from state and get_session_stats without letting null overwrite numbers.
		const stateCu = isRecord(state?.contextUsage) ? state.contextUsage : undefined;
		const statsCu = isRecord(stats.contextUsage) ? stats.contextUsage : undefined;
		const pickNumber = (...vals: unknown[]): number | null => {
			for (const v of vals) if (typeof v === "number" && Number.isFinite(v)) return v;
			return null;
		};
		const contextTokens = pickNumber(stateCu?.tokens, statsCu?.tokens);
		const contextWindow = pickNumber(stateCu?.contextWindow, statsCu?.contextWindow);
		let contextPercent = pickNumber(stateCu?.percent, statsCu?.percent);
		if (contextPercent === null && contextTokens !== null && contextWindow !== null && contextWindow > 0) {
			contextPercent = (contextTokens / contextWindow) * 100;
		}
		const contextUsage = {
			tokens: contextTokens,
			contextWindow,
			percent: contextPercent,
		};

		// Pass through full session billing totals and message counters from SessionStats.
		const rawTokens = isRecord(stats.tokens) ? stats.tokens : {};
		const inputTokens = pickNumber(rawTokens.input) ?? 0;
		const outputTokens = pickNumber(rawTokens.output) ?? 0;
		const cacheReadTokens = pickNumber(rawTokens.cacheRead) ?? 0;
		const cacheWriteTokens = pickNumber(rawTokens.cacheWrite) ?? 0;
		const tokens = {
			input: inputTokens,
			output: outputTokens,
			cacheRead: cacheReadTokens,
			cacheWrite: cacheWriteTokens,
			total: pickNumber(rawTokens.total) ?? (inputTokens + outputTokens + cacheReadTokens + cacheWriteTokens),
		};
		const cost = pickNumber(stats.cost) ?? 0;

		const modelObj = state?.model ?? stats.model;
		const model = isRecord(modelObj)
			? (typeof modelObj.id === "string" ? (typeof modelObj.provider === "string" ? `${modelObj.provider}/${modelObj.id}` : modelObj.id) : String(modelObj.id ?? ""))
			: (typeof modelObj === "string" ? modelObj : null);
		const provider = isRecord(modelObj) && typeof modelObj.provider === "string" ? modelObj.provider : undefined;
		const modelId = isRecord(modelObj) && typeof modelObj.id === "string" ? modelObj.id : undefined;

		return {
			...stats,
			activeSessionId,
			contextTokens,
			contextWindow,
			contextPercent,
			tokens,
			cost,
			userMessages: pickNumber(stats.userMessages) ?? 0,
			assistantMessages: pickNumber(stats.assistantMessages) ?? 0,
			toolCalls: pickNumber(stats.toolCalls) ?? 0,
			toolResults: pickNumber(stats.toolResults) ?? 0,
			totalMessages: pickNumber(stats.totalMessages) ?? 0,
			isStreaming: Boolean(state?.isStreaming ?? stats.isStreaming ?? false),
			model: model || null,
			...(modelId ? { modelId } : {}),
			...(provider ? { provider } : {}),
			thinkingLevel: state?.thinkingLevel ?? stats.thinkingLevel ?? null,
			cwd: state?.cwd ?? stats.cwd ?? this.primaryCwd,
			name: state?.sessionName ?? stats.sessionName ?? stats.name ?? null,
			sessionName: state?.sessionName ?? stats.sessionName ?? null,
			isCompacting: Boolean(state?.isCompacting ?? false),
			contextUsage,
		};
	}

	private async agentTopology(params: Record<string, unknown>): Promise<unknown> {
		const activeSessionId = await this.resolveTargetActiveSessionId(params);
		const client = await this.ensureClient();

		let activeSummaries: SessionSummary[] = [];
		try {
			activeSummaries = await this.listActiveSummaries(client);
		} catch { /* tolerate */ }

		let state: AgentConnectionState | undefined;
		try {
			const entry = this.findAttachedEntryByActiveId(activeSessionId);
			if (entry) {
				state = await entry.connection.getState();
			} else {
				const rawState = unwrapDaemonData(await client.request({ type: "get_connection_state", activeSessionId }, 30_000));
				if (isRecord(rawState)) state = rawState as unknown as AgentConnectionState;
			}
		} catch { /* tolerate */ }

		const selfSummary = activeSummaries.find((s) => s.activeSessionId === activeSessionId)
			?? activeSummaries.find((s) => s.sessionId === state?.sessionId);

		const self: Record<string, unknown> = {
			activeSessionId,
			sessionId: state?.sessionId ?? selfSummary?.sessionId ?? selfSummary?.id,
			id: state?.sessionId ?? selfSummary?.sessionId ?? selfSummary?.id,
			name: state?.sessionName ?? selfSummary?.sessionName ?? null,
			sessionName: state?.sessionName ?? selfSummary?.sessionName ?? null,
			cwd: state?.cwd ?? selfSummary?.cwd ?? this.primaryCwd,
			sessionFile: state?.sessionFile ?? selfSummary?.sessionFile ?? null,
			parentSessionId: selfSummary?.parentSessionId ?? null,
			parentActiveSessionId: selfSummary?.parentActiveSessionId ?? null,
			parentSessionPath: selfSummary?.parentSessionPath ?? null,
			runtimeKind: selfSummary?.runtimeKind ?? "top-level",
			rlmDepth: selfSummary?.rlmDepth ?? 0,
			isStreaming: Boolean(state?.isStreaming ?? selfSummary?.isStreaming ?? false),
			thinkingLevel: state?.thinkingLevel ?? selfSummary?.thinkingLevel ?? null,
			model: state?.model ? `${state.model.provider}/${state.model.id}` : selfSummary?.model ?? null,
		};

		// Children via get_rlm_children (tolerate unsupported command).
		let rawChildren: unknown[] = [];
		try {
			const chData = unwrapDaemonData(await client.request({ type: "get_rlm_children", activeSessionId }, 15_000));
			if (isRecord(chData) && Array.isArray(chData.children)) rawChildren = chData.children;
			else if (Array.isArray(chData)) rawChildren = chData;
		} catch {
			const entry = this.findAttachedEntryByActiveId(activeSessionId);
			if (entry?.connection.getRlmChildSnapshots) {
				try {
					const ch = await entry.connection.getRlmChildSnapshots();
					if (Array.isArray(ch)) rawChildren = ch;
				} catch { /* tolerate */ }
			}
		}

		const children: Record<string, unknown>[] = [];
		const childKeys = new Set<string>();
		for (const c of rawChildren) {
			if (!isRecord(c)) continue;
			const key = String(c.activeSessionId ?? c.id ?? c.sessionName ?? JSON.stringify(c));
			if (childKeys.has(key)) continue;
			childKeys.add(key);
			children.push({
				...c,
				id: c.id ?? c.activeSessionId,
				sessionId: c.sessionId ?? c.id,
				activeSessionId: c.activeSessionId ?? (typeof c.id === "string" ? undefined : undefined),
				name: c.sessionName ?? c.name ?? c.label ?? c.id ?? "child",
			});
		}
		// Also include child sessions from daemon session list (covers passive / non-rlm child runtimes).
		for (const s of activeSummaries) {
			if (s.activeSessionId === activeSessionId) continue;
			const isChild = (s.parentActiveSessionId && s.parentActiveSessionId === activeSessionId) ||
				(!selfSummary?.sessionId || s.parentSessionId !== selfSummary.sessionId ? false : false) ||
				(s.runtimeKind === "subagent" && s.parentSessionId && s.parentSessionId === self.sessionId);
			if (!isChild) continue;
			const key = String(s.activeSessionId ?? s.id);
			if (childKeys.has(key)) continue;
			childKeys.add(key);
			children.push({
				id: s.id,
				sessionId: s.sessionId,
				activeSessionId: s.activeSessionId,
				sessionName: s.sessionName,
				name: s.sessionName ?? s.sessionId ?? s.id,
				label: s.sessionName ?? s.firstMessage ?? s.id,
				status: s.isStreaming ? "running" : "idle",
				model: isRecord(s.model) ? `${String(s.model.provider)}/${String(s.model.id ?? s.model.modelId)}` : s.model,
				cwd: s.cwd,
				sessionFile: s.sessionFile,
				parentSessionId: s.parentSessionId,
				parentActiveSessionId: s.parentActiveSessionId,
				rlmDepth: s.rlmDepth,
				isStreaming: s.isStreaming,
				runtimeKind: s.runtimeKind,
			});
		}

		// Peers via list_agent_peers (supervisor requires workerToken; tolerate auth/unsupported failures).
		let peerList: unknown[] = [];
		let peersRawSource: string = "sessions.list";
		try {
			const peerCmd: Record<string, unknown> & { type: string } = { type: "list_agent_peers" };
			if (typeof params.workerToken === "string") peerCmd.workerToken = params.workerToken;
			const pData = unwrapDaemonData(await client.request(peerCmd, 10_000));
			if (isRecord(pData) && Array.isArray(pData.peers)) {
				peerList = pData.peers;
				peersRawSource = "list_agent_peers";
			}
		} catch { /* fall back to active summaries / roster */ }

		const peers: Record<string, unknown>[] = [];
		const peerIds = new Set<string>();
		for (const p of peerList) {
			if (!isRecord(p)) continue;
			const pActive = typeof p.activeSessionId === "string" ? p.activeSessionId : undefined;
			const pId = String(pActive ?? p.sessionId ?? p.id ?? "");
			if (!pId || pActive === activeSessionId || pId === self.sessionId || pId === activeSessionId) continue;
			if (peerIds.has(pId)) continue;
			peerIds.add(pId);
			peers.push({
				...p,
				id: p.sessionId ?? pId,
				name: p.sessionName ?? p.name ?? pId,
				sessionName: p.sessionName ?? p.name ?? null,
			});
		}
		// Merge sibling/top-level sessions from sessions.list not already included.
		for (const s of activeSummaries) {
			if (s.activeSessionId === activeSessionId) continue;
			const key = String(s.activeSessionId ?? s.sessionId ?? s.id);
			if (peerIds.has(key)) continue;
			const sParent = s.parentSessionId ?? s.parentActiveSessionId ?? null;
			const selfParent = self.parentSessionId ?? self.parentActiveSessionId ?? null;
			// Peers: siblings under same parent, or other top-level roots when self is top-level.
			const isSibling = sParent && selfParent && sParent === selfParent;
			const isTopLevelPeer = !sParent && !selfParent && s.runtimeKind !== "subagent";
			if (!isSibling && !isTopLevelPeer) continue;
			peerIds.add(key);
			peers.push({
				id: s.sessionId,
				sessionId: s.sessionId,
				activeSessionId: s.activeSessionId,
				sessionName: s.sessionName,
				name: s.sessionName ?? s.sessionId ?? s.id,
				cwd: s.cwd,
				sessionFile: s.sessionFile,
				parentSessionId: s.parentSessionId ?? null,
				parentActiveSessionId: s.parentActiveSessionId ?? null,
				rlmDepth: s.rlmDepth,
				runtimeKind: s.runtimeKind,
				isStreaming: s.isStreaming,
				status: s.isStreaming ? "running" : "idle",
			});
		}

		// Parent info.
		let parent: Record<string, unknown> | null = null;
		const parentActive = typeof self.parentActiveSessionId === "string" ? self.parentActiveSessionId : undefined;
		const parentSession = typeof self.parentSessionId === "string" ? self.parentSessionId : undefined;
		if (parentActive || parentSession) {
			const ps = activeSummaries.find((s) =>
				(parentActive && s.activeSessionId === parentActive) || (parentSession && s.sessionId === parentSession),
			);
			if (ps) {
				parent = {
					id: ps.sessionId ?? ps.id,
					sessionId: ps.sessionId,
					activeSessionId: ps.activeSessionId ?? null,
					sessionName: ps.sessionName ?? null,
					name: ps.sessionName ?? ps.sessionId,
					cwd: ps.cwd,
					sessionFile: ps.sessionFile ?? null,
					isStreaming: ps.isStreaming,
					status: ps.isStreaming ? "running" : "idle",
				};
			} else {
				parent = { id: parentSession ?? parentActive, sessionId: parentSession ?? null, activeSessionId: parentActive ?? null, name: null, status: "inactive" };
			}
		}

		return { self, children, peers, parent, peersSource: peersRawSource };
	}

	private async inspectDetail(params: Record<string, unknown>): Promise<unknown> {
		const name = requireString(params.name ?? params.expr, "name");
		const entry = await this.resolveEntryForInspect(params);
		const run = await this.runCode(entry, buildInspectVarDetailCode(name), 30_000, true);
		if (run.error) {
			return { name, error: run.error, kernelSource: run.kernelSource };
		}
		const raw = this.extractJsonFromRun(run);
		if (!isRecord(raw)) {
			return { name, repr: String(raw), isImage: false, isDataFrame: false, sizeLabel: "", kernelSource: run.kernelSource };
		}
		if (raw.error) {
			return { name, error: raw.error, isImage: false, isDataFrame: false, sizeLabel: "", kernelSource: run.kernelSource };
		}
		return {
			...raw,
			name: typeof raw.name === "string" ? raw.name : name,
			isImage: raw.isImage === true,
			isDataFrame: raw.isDataFrame === true,
			sizeLabel: typeof raw.sizeLabel === "string" ? raw.sizeLabel : "",
			kernelSource: run.kernelSource,
		};
	}

	private async inspectRefresh(params: Record<string, unknown>): Promise<unknown> {
		const listed = await this.inspectList(params);
		return isRecord(listed) ? { ...listed, refreshed: true } : { variables: [], refreshed: true };
	}

	private async extensionUiRespond(params: Record<string, unknown>): Promise<unknown> {
		const p = params as unknown as Record<string, unknown>;
		const requestId = requireString(p.requestId, "requestId");
		let response: AgentConnectionExtensionUiResponse;
		if (p.cancelled === true) response = { cancelled: true };
		else if (typeof p.confirmed === "boolean") response = { confirmed: p.confirmed };
		else if (typeof p.value === "string") response = { value: p.value };
		else response = { cancelled: true };

		try {
			const entry = this.requireEntry(typeof p.sessionId === "string" ? p.sessionId : undefined);
			await entry.connection.respondToExtensionUiRequest(requestId, response);
			return { responded: true, requestId };
		} catch (error) {
			// Extension UI replies must never crash the host; report failure gracefully.
			return { responded: false, requestId, error: error instanceof Error ? error.message : String(error) };
		}
	}

	async dispose(): Promise<void> {
		this.rosterSubscribed = false;
		this.clearRosterSubscription();
		for (const [k, w] of [...this.watchers.entries()]) {
			this.watchers.delete(k);
			try { w.unsubscribe(); } catch { /* ignore */ }
			if (w.close) await w.close().catch(() => undefined);
		}
		const uniqueEntries = new Set(this.sessions.values());
		for (const entry of uniqueEntries) {
			entry.active = false;
			entry.subscriptionId = 0;
			try { entry.unsubscribe(); } catch { /* ignore */ }
			if (entry.kernel) await entry.kernel.shutdown().catch(() => undefined);
			await entry.connection.dispose().catch(() => undefined);
		}
		this.sessions.clear();
		this.sessionAliases.clear();
		this.primary = undefined;
		this.daemonReady = false;
		this.clientSocketPath = undefined;
		this.ensureClientInFlight = undefined;
		if (this.client) {
			const c = this.client;
			this.client = undefined;
			try { c.close(); } catch { /* ignore */ }
		}
	}
}
