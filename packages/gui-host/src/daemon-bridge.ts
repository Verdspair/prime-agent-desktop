import { randomUUID } from "node:crypto";
import { closeSync, existsSync, openSync, readSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join as joinPath, resolve as resolvePath } from "node:path";
import { fileURLToPath } from "node:url";
import { inflateSync } from "node:zlib";
import type { ThinkingLevel } from "@earendil-works/pi-agent-core";
import type { ImageContent } from "@earendil-works/pi-ai";
import { ensureInteractiveDaemonRunning } from "../../coding-agent/src/cli/daemon-launch.js";
import { getAgentDir } from "../../coding-agent/src/config.js";
import { findExactModelReferenceMatch } from "../../coding-agent/src/core/model-resolver.js";
import {
	type ExportSessionBundleOptions,
	type ExportSessionBundleResult,
	type ImportSessionBundleOptions,
	type ImportSessionBundleResult,
	isSessionBundleFile,
} from "../../coding-agent/src/core/session-bundle.js";
import { SessionManager } from "../../coding-agent/src/core/session-manager.js";
import {
	parseExportSlashCommandOptions,
	parseImportSlashCommandOptions,
	parseRefineCommandOptions,
	resolveBuiltinSlashCommandName,
} from "../../coding-agent/src/core/slash-commands.js";
import { getSupportedThinkingLevels, THINKING_LEVELS } from "../../coding-agent/src/core/thinking-levels.js";
import { DaemonAgentConnection } from "../../coding-agent/src/modes/agent-connection/daemon-agent-connection.js";
import type {
	AgentConnectionEvent,
	AgentConnectionExtensionUiResponse,
	AgentConnectionModel,
	AgentConnectionSnapshot,
	AgentConnectionState,
} from "../../coding-agent/src/modes/agent-connection/types.js";
import { DaemonClient } from "../../coding-agent/src/modes/daemon/daemon-client.js";
import {
	addTimeoutGrace,
	collectDaemonClientEnv,
	collectDaemonLaunchEnv,
	normalizeTimeoutMs,
} from "../../coding-agent/src/modes/daemon/daemon-protocol.js";
import type { SessionSummary } from "../../coding-agent/src/modes/daemon/daemon-session-list.js";
import { defaultDaemonSocketPath } from "../../coding-agent/src/modes/daemon/daemon-socket.js";
import {
	daemonEnvForSocket,
	desktopAgentDirForSocket,
	desktopSessionDirForSocket,
	prepareDesktopAgentHome,
	resolveDesktopSessionDir as resolveIsolatedDesktopSessionDir,
	resolveRealPathWithFallback,
} from "./daemon-isolation.js";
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
	buildInspectDetailCode,
	buildInspectListCode,
	buildInspectPagedListCode,
	buildInspectVarDetailCode,
	DirectReplKernel,
	INSPECT_TRANSPORT_MIME,
} from "./kernel-runner.js";
import {
	asString,
	BridgeError,
	type InspectAssignParams,
	type InspectDeleteParams,
	type InspectEvalParams,
	isRecord,
	type PythonExecResult,
	type RpcEventSink,
	requireString,
} from "./protocol.js";
import { HubRpcManager } from "./session-daemon-hub.js";
import {
	clearProviderAuth,
	deleteModel,
	deleteProvider,
	fetchRemoteModels,
	listProviders,
	readDesktopSettingsFromDisk,
	readJsonRecord,
	readJsonRecordStrict,
	type SettingsStoreHooks,
	setByDotPathSafe,
	setProviderAuth,
	testProviderConnection,
	upsertModels,
	upsertProvider,
	withSettingsWriteLock,
	writeJsonAtomic,
} from "./settings-store.js";

/** Structural subset of DaemonClient used by the bridge (allows mock injection). */
export interface BridgeDaemonClient {
	readonly isConnected: boolean;
	connect(timeoutMs?: number): Promise<void>;
	close(): void;
	request(
		command: Record<string, unknown> & { type: string },
		timeoutMs?: number,
	): Promise<{ success: boolean; data?: unknown; error?: string }>;
	waitForHello(timeoutMs?: number): Promise<unknown>;
	supportsWorkerToken?(): boolean;
	supportsServerCapability?(capability: string): boolean;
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
	prompt(
		message: string,
		options?: { images?: ImageContent[]; streamingBehavior?: "steer" | "followUp"; queueIfBusy?: boolean },
	): Promise<void>;
	abort(): Promise<void>;
	abortCompaction?(): Promise<void>;
	abortBash?(): Promise<void>;
	watchSession(activeSessionId: string): Promise<
		| {
				subscribe(listener: (event: AgentConnectionEvent) => void | Promise<void>): () => void;
				close(): Promise<void>;
		  }
		| undefined
	>;
	newSession(options?: { parentSession?: string }): Promise<{ cancelled: boolean }>;
	switchSession(sessionPath: string, options?: { cwdOverride?: string }): Promise<{ cancelled: boolean }>;
	fork(
		entryId: string,
		options?: { position?: "before" | "at" },
	): Promise<{ cancelled: boolean; selectedText?: string }>;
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
	exportSessionBundle?(
		options?: Omit<ExportSessionBundleOptions, "sessionPath"> & { sessionPath?: string },
	): Promise<ExportSessionBundleResult>;
	importSessionBundle?(options: ImportSessionBundleOptions): Promise<ImportSessionBundleResult>;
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
	toolUpdateCoalesceMs?: number;
	toolUpdateMaxFlushChars?: number;
}

const DEFAULT_TOOL_UPDATE_COALESCE_MS = 60;
const DEFAULT_TOOL_UPDATE_MAX_FLUSH_CHARS = 64 * 1024;

interface PendingToolUpdate {
	key: string;
	sid: string;
	toolCallId: string;
	toolName: string;
	watched: boolean;
	baseEvent: Record<string, unknown>;
	innerEvent: Record<string, unknown>;
	partialResult: Record<string, unknown>;
	mode: "delta" | "snapshot_content" | "snapshot_stdout";
	text: string;
	omittedChars: number;
	timer: NodeJS.Timeout;
}

interface PendingUserPythonOutput {
	key: string;
	sid: string;
	runId: string;
	name: string;
	watched: boolean;
	baseEvent: Record<string, unknown>;
	innerEvent: Record<string, unknown>;
	chunk: string;
	omittedChars: number;
	timer: NodeJS.Timeout;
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
	client?: BridgeDaemonClient;
	unsubscribe: () => void;
	active: boolean;
	/** Monotonic id of the currently active subscription; stale callbacks bail out. */
	subscriptionId: number;
	activeSessionId?: string;
	sessionId?: string;
	cwd?: string;
	sessionFile?: string;
	model?: AgentConnectionModel;
	kernel?: DirectReplKernel;
	lastNamespaceSnapshot?: Record<string, { type: string; reprPreview: string }>;
	daemonPythonSupported?: boolean;
	agentBusy?: boolean;
	pythonBusy?: boolean;
	activeToolCalls?: Set<string>;
	activePythonToolCalls?: Set<string>;
	activePythonCodePreview?: string;
	activePythonStartedAt?: number;
	lastKernelStatus?: Record<string, unknown>;
	busyStateVersion?: number;
}

const MAX_CODE_PREVIEW_CHARS = 160;

function computeSupportedThinkingLevelsSafe(model: unknown): ThinkingLevel[] | undefined {
	if (!isRecord(model)) return undefined;
	if (typeof model.reasoning !== "boolean") return undefined;
	const levels = getSupportedThinkingLevels(model as unknown as AgentConnectionModel) as ThinkingLevel[];
	return levels.length > 0 ? levels : ["off"];
}

function withSupportedThinkingLevels<T extends AgentConnectionModel>(
	model: T,
): T & { supportedThinkingLevels: ThinkingLevel[] } {
	const levels = getSupportedThinkingLevels(model) as ThinkingLevel[];
	return {
		...model,
		supportedThinkingLevels: levels.length > 0 ? levels : ["off"],
	};
}

function isPythonToolName(name: string | undefined): boolean {
	if (typeof name !== "string") return false;
	const normalized = name.trim().toLowerCase();
	return normalized === "ipython" || normalized === "python" || normalized === "run_python";
}

function compactCodePreview(raw: unknown): string | undefined {
	let text: string | undefined;
	if (typeof raw === "string") {
		text = raw;
	} else if (isRecord(raw)) {
		if (typeof raw.code === "string") {
			text = raw.code;
		} else if (typeof raw.script === "string") {
			text = raw.script;
		}
	}
	if (text === undefined) return undefined;
	const collapsed = text.replace(/\s+/g, " ").trim();
	if (!collapsed) return undefined;
	if (collapsed.length <= MAX_CODE_PREVIEW_CHARS) return collapsed;
	return `${collapsed.slice(0, MAX_CODE_PREVIEW_CHARS - 1)}…`;
}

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

const MAX_SEEN_SEQUENCE_KEYS = 4096;
const MAX_RECENT_LIFECYCLE_SIGS = 32;
const LIFECYCLE_DEDUP_TTL_MS = 1500;

interface ExtractedSessionEventMeta {
	sequence?: number;
	cursor?: { generation: string; sequence: number };
}

function readEventCursor(value: unknown): { generation: string; sequence: number } | undefined {
	if (!isRecord(value)) return undefined;
	const generation = typeof value.generation === "string" ? value.generation : undefined;
	const sequence =
		typeof value.sequence === "number" && Number.isFinite(value.sequence) && value.sequence >= 0
			? value.sequence
			: undefined;
	if (generation === undefined || sequence === undefined) return undefined;
	return { generation, sequence };
}

function readEventSequence(value: unknown): number | undefined {
	return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : undefined;
}

function extractSessionEventMeta(event: AgentConnectionEvent): ExtractedSessionEventMeta {
	const rec = event as unknown as Record<string, unknown>;
	const recMeta = isRecord(rec.meta) ? rec.meta : undefined;
	const inner =
		event.type === "session_event" && isRecord(event.event)
			? (event.event as unknown as Record<string, unknown>)
			: undefined;
	const innerMeta = inner && isRecord(inner.meta) ? inner.meta : undefined;

	const cursor =
		readEventCursor(rec.cursor) ??
		readEventCursor(recMeta?.cursor) ??
		readEventCursor(inner?.cursor) ??
		readEventCursor(innerMeta?.cursor);

	const sequence =
		readEventSequence(rec.sequence) ??
		readEventSequence(recMeta?.sequence) ??
		(cursor ? cursor.sequence : undefined) ??
		readEventSequence(inner?.sequence) ??
		readEventSequence(innerMeta?.sequence);

	return {
		...(sequence !== undefined ? { sequence } : {}),
		...(cursor ? { cursor } : {}),
	};
}

function buildSessionEventMetaFields(event: AgentConnectionEvent): Record<string, unknown> {
	const { sequence: seq, cursor } = extractSessionEventMeta(event);
	const existingMeta = isRecord((event as unknown as Record<string, unknown>).meta)
		? ((event as unknown as Record<string, unknown>).meta as Record<string, unknown>)
		: undefined;
	return {
		...(seq !== undefined ? { sequence: seq } : {}),
		...(cursor
			? {
					cursor,
					meta: {
						...existingMeta,
						sequence: seq ?? cursor.sequence,
						cursor,
					},
				}
			: {}),
	};
}

interface EventDedupState {
	seenSequenceKeys: Set<string>;
	recentLifecycleSigs: Map<string, number>;
}

function createEventDedupState(): EventDedupState {
	return {
		seenSequenceKeys: new Set<string>(),
		recentLifecycleSigs: new Map<string, number>(),
	};
}

function isDuplicateSessionEvent(state: EventDedupState, event: AgentConnectionEvent): boolean {
	const { sequence, cursor } = extractSessionEventMeta(event);
	const seqNum = cursor ? cursor.sequence : sequence;
	if (seqNum !== undefined && (cursor ? seqNum >= 0 : seqNum > 0)) {
		const seqKey = `${cursor?.generation ?? ""}:${seqNum}`;
		if (state.seenSequenceKeys.has(seqKey)) return true;
		state.seenSequenceKeys.add(seqKey);
		if (state.seenSequenceKeys.size > MAX_SEEN_SEQUENCE_KEYS) {
			const oldest = state.seenSequenceKeys.values().next().value;
			if (oldest !== undefined) state.seenSequenceKeys.delete(oldest);
		}
		return false;
	}
	const inner = event.type === "session_event" && event.event ? event.event : undefined;
	if (
		inner &&
		inner.type !== "rlm_child_update" &&
		inner.type !== "message_update" &&
		inner.type !== "tool_execution_update" &&
		inner.type !== "user_python_output"
	) {
		// Fallback dedup for non-delta lifecycle events without sequence metadata.
		// Never dedup text_delta/thinking_delta/user_python_output by content: repeated chunks are legitimate.
		let sig: string;
		try {
			sig = JSON.stringify(inner);
		} catch {
			return false;
		}
		const now = Date.now();
		const prevTs = state.recentLifecycleSigs.get(sig);
		if (prevTs !== undefined && now - prevTs < LIFECYCLE_DEDUP_TTL_MS) return true;
		state.recentLifecycleSigs.delete(sig);
		state.recentLifecycleSigs.set(sig, now);
		if (state.recentLifecycleSigs.size > MAX_RECENT_LIFECYCLE_SIGS) {
			for (const [k, ts] of state.recentLifecycleSigs) {
				if (now - ts >= LIFECYCLE_DEDUP_TTL_MS) {
					state.recentLifecycleSigs.delete(k);
				}
			}
			while (state.recentLifecycleSigs.size > MAX_RECENT_LIFECYCLE_SIGS) {
				const oldest = state.recentLifecycleSigs.keys().next().value;
				if (oldest === undefined) break;
				state.recentLifecycleSigs.delete(oldest);
			}
		}
	}
	return false;
}

function raceWithTimeout<T>(promise: Promise<T>, ms: number, message = "timeout"): Promise<T> {
	promise.catch(() => undefined);
	return new Promise<T>((resolveP, rejectP) => {
		const timer = setTimeout(() => rejectP(new Error(message)), ms);
		if (typeof timer.unref === "function") timer.unref();
		promise.then(
			(val) => {
				clearTimeout(timer);
				resolveP(val);
			},
			(err) => {
				clearTimeout(timer);
				rejectP(err);
			},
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
	private readonly sessionDedup = new Map<string, EventDedupState>();
	private readonly attachInFlight = new Map<string, Promise<SessionEntry>>();
	private readonly watchInFlight = new Map<string, Promise<unknown>>();
	private lastActiveSummaries: SessionSummary[] = [];
	private nextSubscriptionId = 1;
	private primaryCwd = process.cwd();
	private connectPromise: Promise<unknown> | undefined;
	// biome-ignore lint/correctness/noUnusedPrivateClassMembers: read by gui-host unit tests
	private daemonReady = false;
	private readonly hub: HubRpcManager;
	private readonly pendingToolUpdates = new Map<string, PendingToolUpdate>();
	private readonly pendingUserPythonOutputs = new Map<string, PendingUserPythonOutput>();
	private readonly inspectListInFlight = new Map<string, Promise<unknown>>();
	private readonly inspectDetailInFlight = new Map<string, Promise<unknown>>();
	private lastPrimarySessionPath: string | undefined;
	private lastPrimaryActiveSessionId: string | undefined;
	private lastPrimarySocketKey: string | undefined;
	private readonly toolUpdateCoalesceMs: number;
	private readonly toolUpdateMaxFlushChars: number;

	constructor(deps?: Partial<DaemonBridgeDeps>) {
		this.toolUpdateCoalesceMs =
			typeof deps?.toolUpdateCoalesceMs === "number" &&
			Number.isFinite(deps.toolUpdateCoalesceMs) &&
			deps.toolUpdateCoalesceMs >= 0
				? deps.toolUpdateCoalesceMs
				: DEFAULT_TOOL_UPDATE_COALESCE_MS;
		this.toolUpdateMaxFlushChars =
			typeof deps?.toolUpdateMaxFlushChars === "number" &&
			Number.isFinite(deps.toolUpdateMaxFlushChars) &&
			deps.toolUpdateMaxFlushChars > 0
				? deps.toolUpdateMaxFlushChars
				: DEFAULT_TOOL_UPDATE_MAX_FLUSH_CHARS;
		this.deps = {
			createClient:
				deps?.createClient ?? ((socketPath) => new DaemonClient(socketPath) as unknown as BridgeDaemonClient),
			ensureDaemon:
				deps?.ensureDaemon ??
				((socketPath, spawnCwd, env) => {
					if (process.platform !== "win32") {
						validateUnixSocketPathLength(socketPath, process.platform);
						ensurePrivateSocketDir(socketPath, process.platform);
					}
					return ensureInteractiveDaemonRunning(
						socketPath,
						spawnCwd,
						env ?? daemonEnvForSocket(socketPath, process.env),
					);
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
			setSocketPath: (sp) => {
				this.socketPath = sp;
			},
			getPrimaryCwd: () => this.primaryCwd,
			setPrimaryCwd: (cwd) => {
				this.primaryCwd = cwd;
			},
			getPrimaryActiveSessionId: () => this.primary?.activeSessionId,
			clearPrimaryIf: (ids) => {
				if (!this.primary) return;
				const keys = new Set(ids.filter((v): v is string => typeof v === "string" && v.length > 0));
				if (!keys.size) return;
				if (
					(this.primary.activeSessionId && keys.has(this.primary.activeSessionId)) ||
					(this.primary.sessionId && keys.has(this.primary.sessionId)) ||
					keys.has(this.primary.key)
				) {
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
			listActiveSummaries: async (client) =>
				(await this.listActiveSummaries(client)) as unknown as Record<string, unknown>[],
			push: (event, data, sessionId) => this.push(event, data, sessionId),
		});
		void this.hub.startupPreferredDaemon().catch(() => undefined);
	}

	private clearRosterSubscription(): void {
		if (this.rosterClientUnsub) {
			try {
				this.rosterClientUnsub();
			} catch {
				/* ignore */
			}
			this.rosterClientUnsub = undefined;
		}
		this.rosterClient = undefined;
		this.rosterActiveOnClient = undefined;
		this.rosterResubscribeInFlight = undefined;
	}

	private closeWatcherRecord(key: string, watcher: WatchedSession): void {
		this.watchers.delete(key);
		this.clearCoalescedUpdatesForSession(watcher.sessionId);
		try {
			watcher.unsubscribe();
		} catch {
			/* ignore */
		}
		if (watcher.close) void watcher.close().catch(() => undefined);
	}

	private getSessionDedupState(canonicalActiveSessionId: string): EventDedupState {
		let state = this.sessionDedup.get(canonicalActiveSessionId);
		if (!state) {
			state = createEventDedupState();
			this.sessionDedup.set(canonicalActiveSessionId, state);
		}
		return state;
	}

	private closeAllConnectionsForSwitch(): void {
		this.clearRosterSubscription();
		this.clearAllCoalescedUpdates();
		this.inspectListInFlight.clear();
		this.inspectDetailInFlight.clear();
		this.attachInFlight.clear();
		this.watchInFlight.clear();
		this.sessionDedup.clear();
		this.lastActiveSummaries = [];
		for (const [k, w] of [...this.watchers.entries()]) {
			this.closeWatcherRecord(k, w);
		}
		for (const entry of [...new Set(this.sessions.values())]) {
			entry.active = false;
			entry.subscriptionId = 0;
			try {
				entry.unsubscribe();
			} catch {
				/* ignore */
			}
			if (entry.kernel) void entry.kernel.shutdown().catch(() => undefined);
			void entry.connection.dispose().catch(() => undefined);
		}
		this.sessions.clear();
		this.sessionAliases.clear();
		this.primary = undefined;
		this.lastPrimarySessionPath = undefined;
		this.lastPrimaryActiveSessionId = undefined;
		this.lastPrimarySocketKey = undefined;
		this.daemonReady = false;
		this.clientSocketPath = undefined;
		this.ensureClientInFlight = undefined;
		if (this.client) {
			const c = this.client;
			this.client = undefined;
			try {
				c.close();
			} catch {
				/* ignore */
			}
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
			try {
				prepareDesktopAgentHome(daemonEnv);
			} catch {
				/* best-effort first-run seed */
			}
		}
		const restoreArgv = () => {
			this.ensureDaemonInFlight = undefined;
			process.argv[1] = prevArgv1 as string;
			process.execArgv = prevExecArgv;
		};
		try {
			this.ensureDaemonInFlight = Promise.resolve(
				this.deps.ensureDaemon(this.socketPath, spawnCwd, daemonEnv),
			).finally(restoreArgv);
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
			method === "daemons.list" ||
			method === "daemons.connect" ||
			method === "daemons.connections" ||
			method === "session.delete_saved" ||
			method === "session.export" ||
			method === "session.import" ||
			method === "session.stats_detail" ||
			method === "sessions.list" ||
			method === "sessions.saved" ||
			method === "desktop.prefs.get" ||
			method === "desktop.prefs.set"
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
				return fetchRemoteModels(params, undefined, { agentDir: this.resolveActiveAgentDir() });
			case "providers.testConnection":
				return testProviderConnection(params, undefined, { agentDir: this.resolveActiveAgentDir() });
			case "providers.setAuth":
				return setProviderAuth(params, this.settingsStoreHooks());
			case "providers.clearAuth":
				return clearProviderAuth(params, this.settingsStoreHooks());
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
				return entry.connection.compact(
					params.instructions === undefined ? undefined : String(params.instructions),
				);
			}
			case "session.rename":
				return this.sessionRename(params);
			case "session.watch":
				return this.sessionWatch(params);
			case "session.unwatch":
				return this.sessionUnwatch(params);
			case "prompt.send":
			case "session.prompt":
			case "prompt":
				return this.promptSend(params);
			case "agent.abort":
				return this.agentAbort(params);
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
			case "kernel.status":
				return this.handleKernelStatus(params);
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
		if (
			this.client &&
			this.clientSocketPath !== undefined &&
			normalizeSocketKey(this.clientSocketPath) !== targetKey
		) {
			const oldClient = this.client;
			this.client = undefined;
			this.clientSocketPath = undefined;
			this.clearRosterSubscription();
			this.clearAllCoalescedUpdates();
			this.retireEntriesForClient(oldClient);
			try {
				oldClient.close();
			} catch {
				/* ignore */
			}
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
			this.clearAllCoalescedUpdates();
			this.retireEntriesForClient(oldClient);
			try {
				oldClient.close();
			} catch {
				/* ignore */
			}
		}
		const connectPromise = (async (): Promise<BridgeDaemonClient> => {
			const client = this.deps.createClient(targetSocket);
			client.onClose(() => {
				if (this.rosterActiveOnClient === client) {
					this.rosterActiveOnClient = undefined;
				}
				if (this.client !== client) return;
				this.daemonReady = false;
				this.clearAllCoalescedUpdates();
				this.attachInFlight.clear();
				this.watchInFlight.clear();
				this.sessionDedup.clear();
				this.lastActiveSummaries = [];
				for (const [k, w] of [...this.watchers.entries()]) {
					this.closeWatcherRecord(k, w);
				}
				// Retire all non-primary (and inactive) entries immediately so orphaned
				// DaemonAgentConnection reconnect loops do not spam get_connection_state forever.
				this.retireStaleEntries({ keepPrimary: true });
				if (this.primary) {
					this.primary.agentBusy = false;
					this.primary.pythonBusy = false;
					this.primary.activeToolCalls?.clear();
					this.primary.activePythonToolCalls?.clear();
					this.primary.activePythonCodePreview = undefined;
					this.primary.activePythonStartedAt = undefined;
					this.primary.lastKernelStatus = undefined;
				}
				this.push("daemon.disconnected", { socketPath: targetSocket });
			});
			try {
				await client.connect(15_000);
			} catch (err) {
				try {
					client.close();
				} catch {
					/* ignore */
				}
				throw err;
			}
			// If socketPath switched while connecting, close the stale client and reconnect to the current socket.
			if (normalizeSocketKey(this.socketPath) !== targetKey) {
				try {
					client.close();
				} catch {
					/* ignore */
				}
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
		const cwd = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : process.cwd();
		const sessionPath = asString(params.sessionPath ?? params.sessionFile)?.trim() || undefined;
		const activeSessionId = asString(params.activeSessionId ?? params.sessionId)?.trim() || undefined;
		this.primaryCwd = cwd;
		if (typeof params.socketPath === "string" && params.socketPath) {
			const prevKey = normalizeSocketKey(this.socketPath);
			const nextKey = normalizeSocketKey(params.socketPath);
			this.socketPath = params.socketPath;
			if (prevKey !== nextKey) {
				this.lastPrimarySessionPath = undefined;
				this.lastPrimaryActiveSessionId = undefined;
				this.lastPrimarySocketKey = undefined;
			}
		}
		await this.ensureDaemon(cwd);
		const client = await this.ensureClient();
		// Clean up stale non-primary entries and any primary bound to a dead/replaced client.
		this.retireStaleEntries({ keepPrimary: true, keepActiveSessionId: activeSessionId, matchingClient: client });

		const currentSocketKey = normalizeSocketKey(this.socketPath);
		const reopenSessionPath = async (targetPath: string): Promise<SessionSummary> => {
			const resolvedSessionPath = resolveRealPathWithFallback(targetPath);
			const originalCwd = this.readSessionOriginalCwd(resolvedSessionPath) ?? cwd;
			const createAgentDir = this.resolveSessionCreateAgentDir();
			return unwrapDaemonData(
				await client.request(
					{
						type: "create",
						sessionPath: resolvedSessionPath,
						config: {
							cwd: originalCwd,
							...(createAgentDir ? { agentDir: createAgentDir } : {}),
							executionMode: "interactive",
						},
						env: collectDaemonClientEnv(),
						launchEnv: this.collectLaunchEnvForCurrentSocket(),
						lifecycle: "resident",
					},
					60_000,
				),
			) as SessionSummary;
		};

		const isFailed = (s: SessionSummary): boolean => s.workerState === "failed" || s.statusLabel === "failed";
		const isReady = (s: SessionSummary): boolean =>
			!isFailed(s) && s.workerState !== "recovering" && s.statusLabel !== "recovering";

		let summary: SessionSummary | undefined;
		let targetActiveSessionId = activeSessionId;
		if (sessionPath) {
			const active = await this.listActiveSummaries(client);
			const canon = canonicalPath(sessionPath);
			summary =
				(activeSessionId
					? active.find(
							(s) =>
								s.activeSessionId === activeSessionId &&
								s.sessionFile &&
								canonicalPath(s.sessionFile) === canon,
						)
					: undefined) ??
				active.find((s) => s.sessionFile && canonicalPath(s.sessionFile) === canon && s.activeSessionId);
			if (summary?.activeSessionId && !isFailed(summary)) {
				targetActiveSessionId = summary.activeSessionId;
			} else {
				const created = await reopenSessionPath(sessionPath);
				summary = created;
				targetActiveSessionId = created.activeSessionId;
			}
		} else if (targetActiveSessionId) {
			const active = await this.listActiveSummaries(client).catch(() => [] as SessionSummary[]);
			summary = active.find(
				(s) =>
					s.activeSessionId === targetActiveSessionId ||
					s.sessionId === targetActiveSessionId ||
					s.id === targetActiveSessionId,
			);
			if (summary?.activeSessionId && !isFailed(summary)) {
				targetActiveSessionId = summary.activeSessionId;
			} else {
				const fallbackPath =
					summary?.sessionFile ??
					(this.lastPrimarySocketKey === currentSocketKey &&
					this.lastPrimaryActiveSessionId === targetActiveSessionId
						? this.lastPrimarySessionPath
						: undefined);
				if (fallbackPath) {
					const created = await reopenSessionPath(fallbackPath);
					summary = created;
					targetActiveSessionId = created.activeSessionId;
				}
			}
		} else {
			const active = await this.listActiveSummaries(client);
			const canonCwd = canonicalPath(cwd);
			const sameCwd = (s: SessionSummary): boolean =>
				Boolean(s.cwd && (s.cwd === cwd || canonicalPath(s.cwd) === canonCwd));
			const rememberedPath =
				this.lastPrimarySocketKey === currentSocketKey ? this.lastPrimarySessionPath : undefined;
			const rememberedCanon = rememberedPath ? canonicalPath(rememberedPath) : undefined;
			const rememberedMatch = rememberedCanon
				? active.find(
						(s) =>
							s.runtimeKind !== "subagent" &&
							s.sessionFile &&
							canonicalPath(s.sessionFile) === rememberedCanon &&
							s.activeSessionId,
					)
				: undefined;
			summary =
				(rememberedMatch && isReady(rememberedMatch) ? rememberedMatch : undefined) ??
				active.find((s) => sameCwd(s) && s.runtimeKind !== "subagent" && isReady(s)) ??
				active.find((s) => s.runtimeKind !== "subagent" && isReady(s));
			if (summary?.activeSessionId) {
				targetActiveSessionId = summary.activeSessionId;
			} else if (rememberedPath) {
				const created = await reopenSessionPath(rememberedPath);
				summary = created;
				targetActiveSessionId = created.activeSessionId;
			} else {
				const createAgentDir = this.resolveSessionCreateAgentDir();
				const created = unwrapDaemonData(
					await client.request(
						{
							type: "create",
							config: {
								cwd,
								...(createAgentDir ? { agentDir: createAgentDir } : {}),
								executionMode: "interactive",
							},
							env: collectDaemonClientEnv(),
							launchEnv: this.collectLaunchEnvForCurrentSocket(),
							lifecycle: "resident",
						},
						60_000,
					),
				) as SessionSummary;
				summary = created;
				targetActiveSessionId = created.activeSessionId;
			}
		}

		if (!targetActiveSessionId) {
			throw new BridgeError("daemon_error", "No activeSessionId available to attach");
		}

		const { state, reused } = await this.attachPrimarySession(client, targetActiveSessionId);
		this.retireStaleEntries({ keepPrimary: true, matchingClient: client });
		this.lastPrimarySessionPath =
			state.sessionFile ?? summary?.sessionFile ?? sessionPath ?? this.lastPrimarySessionPath;
		this.lastPrimaryActiveSessionId = state.activeSessionId ?? targetActiveSessionId;
		this.lastPrimarySocketKey = currentSocketKey;
		this.push(
			"daemon.ready",
			{ activeSessionId: state.activeSessionId, cwd: state.cwd, socketPath: this.socketPath },
			state.activeSessionId,
		);
		return { state, reused };
	}

	private async attachPrimarySession(
		client: BridgeDaemonClient,
		targetActiveSessionId: string,
	): Promise<{ state: AgentConnectionState; reused: boolean }> {
		// Reuse an existing primary connection when attaching to the same activeSessionId on the same client.
		if (
			this.primary &&
			this.primary.active &&
			(!this.primary.client || this.primary.client === client) &&
			(this.primary.activeSessionId === targetActiveSessionId || this.primary.key === targetActiveSessionId)
		) {
			this.closeWatchersForSession(targetActiveSessionId, this.primary.sessionId);
			await this.initialSync(this.primary);
			this.daemonReady = true;
			const state = await this.primary.connection.getState();
			this.updateEntryMetadata(this.primary, state);
			return { state, reused: true };
		}
		// If a non-primary attached entry already streams this session on the same client, promote it
		// instead of attaching a second connection and duplicating every delta.
		const alreadyAttached = this.findEntryByAnySessionId(targetActiveSessionId);
		if (
			alreadyAttached &&
			alreadyAttached !== this.primary &&
			alreadyAttached.active &&
			(!alreadyAttached.client || alreadyAttached.client === client)
		) {
			const oldPrimary = this.primary;
			this.primary = alreadyAttached;
			if (oldPrimary) this.retirePrimaryBinding(oldPrimary);
			await this.initialSync(alreadyAttached);
			this.daemonReady = true;
			const state = await alreadyAttached.connection.getState();
			this.updateEntryMetadata(alreadyAttached, state);
			return { state, reused: true };
		}

		if (
			this.primary &&
			this.primary.activeSessionId !== targetActiveSessionId &&
			this.primary.key !== targetActiveSessionId
		) {
			const oldPrimary = this.primary;
			this.primary = undefined;
			this.retirePrimaryBinding(oldPrimary);
		}

		const { entry, reused } = await this.attachAndRegisterSingleFlight(client, targetActiveSessionId);
		if (this.primary && this.primary !== entry) {
			const oldPrimary = this.primary;
			this.primary = entry;
			this.retirePrimaryBinding(oldPrimary);
		} else {
			this.primary = entry;
		}
		await this.initialSync(entry);
		this.daemonReady = true;
		const state = await entry.connection.getState();
		this.updateEntryMetadata(entry, state);
		return { state, reused };
	}

	private async attachAndRegisterSingleFlight(
		client: BridgeDaemonClient,
		activeSessionId: string,
	): Promise<{ entry: SessionEntry; reused: boolean }> {
		const existing = this.findEntryByAnySessionId(activeSessionId);
		if (existing && existing.active && (!existing.client || existing.client === client)) {
			return { entry: existing, reused: true };
		}
		const inFlight = this.attachInFlight.get(activeSessionId);
		if (inFlight) {
			const entry = await inFlight;
			if (entry.active && (!entry.client || entry.client === client)) {
				return { entry, reused: true };
			}
		}
		let attachPromise: Promise<SessionEntry> | undefined;
		const createdPromise = (async (): Promise<SessionEntry> => {
			const connection = await this.deps.attach(client, activeSessionId);
			if (this.attachInFlight.get(activeSessionId) !== attachPromise || (this.client && this.client !== client)) {
				void connection.dispose().catch(() => undefined);
				throw new BridgeError("not_connected", "Daemon connection changed while attaching session");
			}
			const concurrent = this.findEntryByAnySessionId(activeSessionId);
			if (concurrent && concurrent.active && (!concurrent.client || concurrent.client === client)) {
				if (concurrent.connection !== connection) {
					void connection.dispose().catch(() => undefined);
				}
				return concurrent;
			}
			return this.registerSessionEntry(connection, activeSessionId, client);
		})();
		attachPromise = createdPromise;
		this.attachInFlight.set(activeSessionId, createdPromise);
		try {
			const entry = await createdPromise;
			return { entry, reused: false };
		} finally {
			if (this.attachInFlight.get(activeSessionId) === createdPromise) {
				this.attachInFlight.delete(activeSessionId);
			}
		}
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

	private updateEntryMetadata(
		entry: SessionEntry,
		state: AgentConnectionState,
		options?: { expectedBusyVersion?: number },
	): void {
		const prevActiveSessionId = entry.activeSessionId;
		const prevSessionId = entry.sessionId;
		const prevKey = entry.key;
		if (state.activeSessionId) entry.activeSessionId = state.activeSessionId;
		if (state.sessionId) entry.sessionId = state.sessionId;
		if (state.cwd) entry.cwd = state.cwd;
		if (state.sessionFile) entry.sessionFile = state.sessionFile;
		if (state.model) entry.model = state.model;
		if (prevSessionId && entry.sessionId && prevSessionId !== entry.sessionId) {
			if (this.sessionAliases.get(prevSessionId) === entry) {
				this.sessionAliases.delete(prevSessionId);
			}
			if (
				this.sessions.get(prevSessionId) === entry &&
				prevSessionId !== entry.activeSessionId &&
				prevSessionId !== entry.key
			) {
				this.sessions.delete(prevSessionId);
			}
		}
		if (prevActiveSessionId && entry.activeSessionId && prevActiveSessionId !== entry.activeSessionId) {
			if (this.sessions.get(prevActiveSessionId) === entry) {
				this.sessions.delete(prevActiveSessionId);
			}
			if (this.sessionAliases.get(prevActiveSessionId) === entry) {
				this.sessionAliases.delete(prevActiveSessionId);
			}
			entry.key = entry.activeSessionId;
			if (prevKey !== entry.key && this.sessions.get(prevKey) === entry) {
				this.sessions.delete(prevKey);
			}
		}
		const busyVersionMatches =
			options?.expectedBusyVersion === undefined || (entry.busyStateVersion ?? 0) === options.expectedBusyVersion;
		if (typeof state.isStreaming === "boolean" && busyVersionMatches) {
			entry.agentBusy = state.isStreaming;
			if (!state.isStreaming) {
				entry.activeToolCalls?.clear();
				entry.activePythonToolCalls?.clear();
				if (!entry.pythonBusy) {
					entry.activePythonCodePreview = undefined;
					entry.activePythonStartedAt = undefined;
				}
			}
		}
		if (entry === this.primary) {
			if (state.sessionFile) this.lastPrimarySessionPath = state.sessionFile;
			if (state.activeSessionId) this.lastPrimaryActiveSessionId = state.activeSessionId;
			this.lastPrimarySocketKey = normalizeSocketKey(this.socketPath);
		}
		this.indexSessionEntryAliases(entry);
		this.closeWatchersForSession(entry.activeSessionId, entry.sessionId, entry.key);
	}

	private registerSessionEntry(
		connection: BridgeSessionConnection,
		activeSessionId: string,
		client?: BridgeDaemonClient,
	): SessionEntry {
		const key = activeSessionId;
		const existing = this.sessions.get(key) ?? this.findAttachedEntryByActiveId(activeSessionId);
		// Close any pre-existing watcher subscriptions for this session so a watcher
		// and an attached primary connection never stream the same session twice.
		this.closeWatchersForSession(activeSessionId);
		if (existing) {
			// Strict single-subscription invariant: always unsubscribe the previous
			// connection's listener before subscribing the replacement connection.
			existing.active = false;
			try {
				existing.unsubscribe();
			} catch {
				/* ignore */
			}
			existing.unsubscribe = () => {};
			if (existing.connection !== connection) {
				void existing.connection.dispose().catch(() => undefined);
			}
		}
		const entry: SessionEntry = existing ?? {
			key,
			connection,
			client: client ?? this.client,
			unsubscribe: () => {},
			active: true,
			subscriptionId: 0,
			activeToolCalls: new Set<string>(),
			activePythonToolCalls: new Set<string>(),
		};
		entry.key = key;
		entry.connection = connection;
		entry.client = client ?? this.client;
		entry.active = true;
		entry.activeSessionId = activeSessionId;
		if (!entry.activeToolCalls) entry.activeToolCalls = new Set<string>();
		if (!entry.activePythonToolCalls) entry.activePythonToolCalls = new Set<string>();
		const subscriptionId = ++this.nextSubscriptionId;
		entry.subscriptionId = subscriptionId;
		const unsubscribe = connection.subscribe((event) => {
			if (!entry.active || entry.subscriptionId !== subscriptionId) return;
			this.onSessionConnectionEvent(entry, event, activeSessionId);
		});
		entry.unsubscribe = () => {
			try {
				unsubscribe();
			} catch {
				/* ignore */
			}
		};
		this.indexSessionEntryAliases(entry);
		// Register by persisted sessionId too once known.
		const busyVersionBeforeGetState = entry.busyStateVersion ?? 0;
		void connection
			.getState()
			.then((st) => {
				if (entry.active && entry.subscriptionId === subscriptionId) {
					this.updateEntryMetadata(entry, st, { expectedBusyVersion: busyVersionBeforeGetState });
				}
			})
			.catch(() => undefined);
		return entry;
	}

	private static extractTextOnlyContent(content: unknown): string | undefined {
		if (content === undefined || content === null) return "";
		if (!Array.isArray(content)) return undefined;
		let out = "";
		for (const item of content) {
			if (!isRecord(item) || item.type !== "text" || typeof item.text !== "string") {
				return undefined;
			}
			out += item.text;
		}
		return out;
	}

	private static mergeBoundedFlushText(
		existing: string,
		incoming: string,
		existingOmitted: number,
		maxChars: number,
		isSnapshot: boolean,
	): { text: string; omittedChars: number } {
		const combined = isSnapshot ? incoming : existing + incoming;
		const omitted = isSnapshot ? 0 : existingOmitted;
		if (combined.length <= maxChars) {
			return { text: combined, omittedChars: omitted };
		}
		const keep = Math.max(0, maxChars - 64);
		const dropped = combined.length - keep;
		return {
			text: keep > 0 ? combined.slice(combined.length - keep) : "",
			omittedChars: omitted + dropped,
		};
	}

	private static finalizeBoundedFlushText(text: string, omittedChars: number, maxChars: number): string {
		if (omittedChars <= 0) {
			return text.length > maxChars ? text.slice(text.length - maxChars) : text;
		}
		const prefix = `... [${omittedChars} chars omitted] ...\n`;
		const maxBody = Math.max(0, maxChars - prefix.length);
		const body = text.length > maxBody ? text.slice(text.length - maxBody) : text;
		return prefix + body;
	}

	private flushToolUpdateKey(key: string): void {
		const pending = this.pendingToolUpdates.get(key);
		if (!pending) return;
		this.pendingToolUpdates.delete(key);
		clearTimeout(pending.timer);
		const finalText = DaemonBridge.finalizeBoundedFlushText(
			pending.text,
			pending.omittedChars,
			this.toolUpdateMaxFlushChars,
		);
		let nextPartial: Record<string, unknown>;
		if (pending.mode === "snapshot_stdout") {
			const prevDetails = isRecord(pending.partialResult.details) ? pending.partialResult.details : {};
			nextPartial = {
				...pending.partialResult,
				details: { ...prevDetails, stdout: finalText },
			};
		} else {
			nextPartial = {
				...pending.partialResult,
				content: [{ type: "text", text: finalText }],
			};
		}
		const nextInner: Record<string, unknown> = {
			...pending.innerEvent,
			partialResult: nextPartial,
		};
		const metaFields = buildSessionEventMetaFields(pending.baseEvent as unknown as AgentConnectionEvent);
		const envelope = pending.watched
			? { activeSessionId: pending.sid, ...pending.baseEvent, ...metaFields, event: nextInner, watched: true }
			: { activeSessionId: pending.sid, ...pending.baseEvent, ...metaFields, event: nextInner };
		this.push("session.event", envelope, pending.sid);
	}

	private flushUserPythonOutputKey(key: string): void {
		const pending = this.pendingUserPythonOutputs.get(key);
		if (!pending) return;
		this.pendingUserPythonOutputs.delete(key);
		clearTimeout(pending.timer);
		const finalChunk = DaemonBridge.finalizeBoundedFlushText(
			pending.chunk,
			pending.omittedChars,
			this.toolUpdateMaxFlushChars,
		);
		const nextInner: Record<string, unknown> = {
			...pending.innerEvent,
			chunk: finalChunk,
		};
		const metaFields = buildSessionEventMetaFields(pending.baseEvent as unknown as AgentConnectionEvent);
		const envelope = pending.watched
			? { activeSessionId: pending.sid, ...pending.baseEvent, ...metaFields, event: nextInner, watched: true }
			: { activeSessionId: pending.sid, ...pending.baseEvent, ...metaFields, event: nextInner };
		this.push("session.event", envelope, pending.sid);
	}

	private flushToolUpdateForCall(sid: string, toolCallId?: string): void {
		for (const [k, p] of [...this.pendingToolUpdates.entries()]) {
			if (p.sid === sid && (toolCallId === undefined || p.toolCallId === toolCallId)) {
				this.flushToolUpdateKey(k);
			}
		}
	}

	private flushUserPythonOutputsForSession(sid: string, runId?: string, excludeName?: string): void {
		for (const [k, p] of [...this.pendingUserPythonOutputs.entries()]) {
			if (
				p.sid === sid &&
				(runId === undefined || p.runId === runId) &&
				(excludeName === undefined || p.name !== excludeName)
			) {
				this.flushUserPythonOutputKey(k);
			}
		}
	}

	private flushCoalescedUpdatesForSession(sid: string): void {
		this.flushToolUpdateForCall(sid);
		this.flushUserPythonOutputsForSession(sid);
	}

	private clearCoalescedUpdatesForSession(sid: string): void {
		for (const [k, p] of [...this.pendingToolUpdates.entries()]) {
			if (p.sid === sid) {
				clearTimeout(p.timer);
				this.pendingToolUpdates.delete(k);
			}
		}
		for (const [k, p] of [...this.pendingUserPythonOutputs.entries()]) {
			if (p.sid === sid) {
				clearTimeout(p.timer);
				this.pendingUserPythonOutputs.delete(k);
			}
		}
	}

	private clearAllCoalescedUpdates(): void {
		for (const p of this.pendingToolUpdates.values()) {
			clearTimeout(p.timer);
		}
		this.pendingToolUpdates.clear();
		for (const p of this.pendingUserPythonOutputs.values()) {
			clearTimeout(p.timer);
		}
		this.pendingUserPythonOutputs.clear();
	}

	private tryCoalesceSessionEvent(sid: string, event: AgentConnectionEvent, watched: boolean): boolean {
		if (event.type !== "session_event" || !isRecord(event.event)) return false;
		const inner = event.event as unknown as Record<string, unknown>;
		const innerType = typeof inner.type === "string" ? inner.type : "";
		const baseEvent = event as unknown as Record<string, unknown>;

		if (innerType === "tool_execution_update") {
			const toolCallId = typeof inner.toolCallId === "string" ? inner.toolCallId : "";
			const toolName = typeof inner.toolName === "string" ? inner.toolName : "";
			const partial = isRecord(inner.partialResult) ? inner.partialResult : undefined;
			if (!partial) {
				this.flushToolUpdateForCall(sid, toolCallId || undefined);
				return false;
			}
			const details = isRecord(partial.details) ? partial.details : undefined;
			if (details?.status === "starting") {
				this.flushToolUpdateForCall(sid, toolCallId || undefined);
				return false;
			}

			const key = `${sid}\0${toolCallId || toolName || "default"}\0${watched ? "w" : "a"}`;
			let mode: PendingToolUpdate["mode"];
			let incomingText: string;

			if (typeof details?.stdout === "string") {
				mode = "snapshot_stdout";
				incomingText = details.stdout;
			} else {
				const textOnly = DaemonBridge.extractTextOnlyContent(partial.content);
				if (textOnly === undefined) {
					// Non-text content (e.g. images): flush prior buffered text and emit immediately.
					this.flushToolUpdateForCall(sid, toolCallId || undefined);
					return false;
				}
				incomingText = textOnly;
				const prev = this.pendingToolUpdates.get(key);
				if (toolName === "bash") {
					mode = "snapshot_content";
				} else if (toolName === "ipython" || toolName === "python" || toolName === "repl") {
					mode = "delta";
				} else if (
					prev &&
					prev.text.length > 0 &&
					incomingText.length >= prev.text.length &&
					incomingText.startsWith(prev.text)
				) {
					mode = "snapshot_content";
				} else {
					mode = "delta";
				}
			}

			const existing = this.pendingToolUpdates.get(key);
			if (existing && existing.mode !== mode) {
				this.flushToolUpdateKey(key);
			}

			const current = this.pendingToolUpdates.get(key);
			const isSnapshot = mode !== "delta";
			if (current) {
				const merged = DaemonBridge.mergeBoundedFlushText(
					current.text,
					incomingText,
					current.omittedChars,
					this.toolUpdateMaxFlushChars,
					isSnapshot,
				);
				current.text = merged.text;
				current.omittedChars = merged.omittedChars;
				current.baseEvent = baseEvent;
				current.innerEvent = {
					...current.innerEvent,
					...inner,
					...(inner.args === undefined && current.innerEvent.args !== undefined
						? { args: current.innerEvent.args }
						: {}),
				};
				current.partialResult = partial;
				return true;
			}

			const merged = DaemonBridge.mergeBoundedFlushText(
				"",
				incomingText,
				0,
				this.toolUpdateMaxFlushChars,
				isSnapshot,
			);
			const timer = setTimeout(() => this.flushToolUpdateKey(key), this.toolUpdateCoalesceMs);
			if (typeof timer.unref === "function") timer.unref();
			this.pendingToolUpdates.set(key, {
				key,
				sid,
				toolCallId,
				toolName,
				watched,
				baseEvent,
				innerEvent: inner,
				partialResult: partial,
				mode,
				text: merged.text,
				omittedChars: merged.omittedChars,
				timer,
			});
			return true;
		}

		if (innerType === "user_python_output") {
			const incomingChunk =
				typeof inner.chunk === "string" ? inner.chunk : typeof inner.text === "string" ? inner.text : undefined;
			if (incomingChunk === undefined) return false;
			const runId = typeof inner.runId === "string" ? inner.runId : "";
			const name = typeof inner.name === "string" ? inner.name : "stdout";
			// Preserve stdout/stderr ordering when stream switches within the same run.
			this.flushUserPythonOutputsForSession(sid, runId, name);
			const key = `${sid}\0${runId}\0${name}\0${watched ? "w" : "a"}`;
			const current = this.pendingUserPythonOutputs.get(key);
			if (current) {
				const merged = DaemonBridge.mergeBoundedFlushText(
					current.chunk,
					incomingChunk,
					current.omittedChars,
					this.toolUpdateMaxFlushChars,
					false,
				);
				current.chunk = merged.text;
				current.omittedChars = merged.omittedChars;
				current.baseEvent = baseEvent;
				current.innerEvent = inner;
				return true;
			}
			const merged = DaemonBridge.mergeBoundedFlushText("", incomingChunk, 0, this.toolUpdateMaxFlushChars, false);
			const timer = setTimeout(() => this.flushUserPythonOutputKey(key), this.toolUpdateCoalesceMs);
			if (typeof timer.unref === "function") timer.unref();
			this.pendingUserPythonOutputs.set(key, {
				key,
				sid,
				runId,
				name,
				watched,
				baseEvent,
				innerEvent: inner,
				chunk: merged.text,
				omittedChars: merged.omittedChars,
				timer,
			});
			return true;
		}

		return false;
	}

	private onSessionConnectionEvent(entry: SessionEntry, event: AgentConnectionEvent, fallbackSessionId: string): void {
		if (!entry.active) return;
		const sid = entry.activeSessionId ?? fallbackSessionId;
		if (isDuplicateSessionEvent(this.getSessionDedupState(sid), event)) return;
		if (event.type === "session_replaced" || event.type === "session_resynced") {
			this.flushCoalescedUpdatesForSession(sid);
			const prevPersistentSessionId = entry.sessionId;
			const st = event.type === "session_replaced" ? event.state : event.snapshot?.state;
			const isTrueReplacement =
				event.type === "session_replaced" ||
				Boolean(prevPersistentSessionId && st?.sessionId && prevPersistentSessionId !== st.sessionId);
			const messageCount =
				event.type === "session_replaced" ? (event.messages?.length ?? 0) : (event.snapshot?.messages?.length ?? 0);
			if (isTrueReplacement) {
				entry.agentBusy = Boolean(st?.isStreaming);
				entry.pythonBusy = false;
				entry.activeToolCalls?.clear();
				entry.activePythonToolCalls?.clear();
				entry.activePythonCodePreview = undefined;
				entry.activePythonStartedAt = undefined;
				entry.lastKernelStatus = undefined;
				this.sessionDedup.delete(sid);
				if (st?.activeSessionId && st.activeSessionId !== sid) {
					this.sessionDedup.delete(st.activeSessionId);
				}
			} else {
				// Same-session catch-up resync (e.g. socket backpressure or reconnect): keep
				// live tool/kernel tracking intact while still streaming; only clear when idle.
				if (typeof st?.isStreaming === "boolean") {
					entry.agentBusy = st.isStreaming;
					if (!st.isStreaming) {
						entry.activeToolCalls?.clear();
						entry.activePythonToolCalls?.clear();
						if (!entry.pythonBusy) {
							entry.activePythonCodePreview = undefined;
							entry.activePythonStartedAt = undefined;
							entry.lastKernelStatus = undefined;
						}
					}
				}
			}
			// Keep both activeSessionId and persistent sessionId mappings in sync and prune replaced aliases.
			if (st) this.updateEntryMetadata(entry, st);
			const nextSid = st?.activeSessionId ?? entry.activeSessionId ?? sid;
			this.closeWatchersForSession(nextSid, entry.sessionId, entry.key);
			if (isTrueReplacement) {
				this.push(
					"session.replaced",
					{
						activeSessionId: nextSid,
						type: "session_replaced",
						...(st ? { state: st } : {}),
						messageCount,
					},
					nextSid,
				);
			} else {
				this.push(
					"session.resynced",
					{
						activeSessionId: nextSid,
						type: "session_resynced",
						...(st ? { state: st } : {}),
						...(typeof st?.isStreaming === "boolean" ? { isStreaming: st.isStreaming } : {}),
						messageCount,
					},
					nextSid,
				);
			}
			return;
		}
		if (event.type === "extension_ui_request") {
			this.push("extension_ui_request", { ...event.request, sessionId: sid }, sid);
			return;
		}
		if (event.type === "closed") {
			entry.active = false;
			entry.agentBusy = false;
			entry.pythonBusy = false;
			entry.activeToolCalls?.clear();
			entry.activePythonToolCalls?.clear();
			entry.activePythonCodePreview = undefined;
			entry.activePythonStartedAt = undefined;
			entry.lastKernelStatus = undefined;
			this.clearCoalescedUpdatesForSession(sid);
			this.sessionDedup.delete(sid);
			this.push("session.closed", { error: event.error, activeSessionId: sid }, sid);
			if (entry !== this.primary) {
				this.retirePrimaryBinding(entry);
			}
			return;
		}
		if (event.type === "session_event" && isRecord(event.event)) {
			const inner = event.event as unknown as Record<string, unknown>;
			const innerType = typeof inner.type === "string" ? inner.type : "";
			const kernelSource = entry.daemonPythonSupported === false ? "fallback-isolated" : "daemon";
			if (innerType === "agent_start") {
				entry.agentBusy = true;
				entry.busyStateVersion = (entry.busyStateVersion ?? 0) + 1;
			} else if (innerType === "tool_execution_start") {
				if (!entry.activeToolCalls) entry.activeToolCalls = new Set<string>();
				const tcId = typeof inner.toolCallId === "string" && inner.toolCallId ? inner.toolCallId : "__tool__";
				entry.activeToolCalls.add(tcId);
				const toolName = typeof inner.toolName === "string" ? inner.toolName : undefined;
				if (isPythonToolName(toolName)) {
					if (!entry.activePythonToolCalls) entry.activePythonToolCalls = new Set<string>();
					entry.activePythonToolCalls.add(tcId);
					entry.activePythonCodePreview = compactCodePreview(inner.args) ?? entry.activePythonCodePreview;
					entry.activePythonStartedAt = Date.now();
					const statusPayload = {
						activeSessionId: sid,
						state: "executing",
						busy: true,
						source: "tool",
						toolName,
						...(entry.activePythonCodePreview !== undefined
							? { codePreview: entry.activePythonCodePreview }
							: {}),
						startedAt: entry.activePythonStartedAt,
						agentBusy: Boolean(entry.agentBusy),
						kernelSource,
					};
					entry.lastKernelStatus = statusPayload;
					this.push("python.kernel_status", statusPayload, sid);
				}
				entry.busyStateVersion = (entry.busyStateVersion ?? 0) + 1;
			} else if (innerType === "tool_execution_end") {
				const tcId = typeof inner.toolCallId === "string" && inner.toolCallId ? inner.toolCallId : undefined;
				this.flushToolUpdateForCall(sid, tcId);
				entry.activeToolCalls?.delete(tcId ?? "__tool__");
				const toolName = typeof inner.toolName === "string" ? inner.toolName : undefined;
				let removedPythonTool = entry.activePythonToolCalls?.delete(tcId ?? "__tool__") ?? false;
				if (!removedPythonTool && isPythonToolName(toolName) && (entry.activePythonToolCalls?.size ?? 0) > 0) {
					entry.activePythonToolCalls?.clear();
					removedPythonTool = true;
				}
				if (removedPythonTool && (entry.activePythonToolCalls?.size ?? 0) === 0 && !entry.pythonBusy) {
					entry.activePythonCodePreview = undefined;
					entry.activePythonStartedAt = undefined;
					const statusPayload = {
						activeSessionId: sid,
						state: "idle",
						busy: false,
						agentBusy: Boolean(entry.agentBusy),
						kernelSource,
					};
					entry.lastKernelStatus = statusPayload;
					this.push("python.kernel_status", statusPayload, sid);
				}
				entry.busyStateVersion = (entry.busyStateVersion ?? 0) + 1;
			} else if (innerType === "user_python_start") {
				entry.pythonBusy = true;
				entry.activePythonCodePreview = compactCodePreview(inner.code);
				entry.activePythonStartedAt = Date.now();
				const statusPayload = {
					activeSessionId: sid,
					state: "executing",
					busy: true,
					source: "user_python",
					...(entry.activePythonCodePreview !== undefined ? { codePreview: entry.activePythonCodePreview } : {}),
					startedAt: entry.activePythonStartedAt,
					agentBusy: Boolean(entry.agentBusy),
					kernelSource,
				};
				entry.lastKernelStatus = statusPayload;
				this.push("python.kernel_status", statusPayload, sid);
				entry.busyStateVersion = (entry.busyStateVersion ?? 0) + 1;
			} else if (innerType === "user_python_end") {
				this.flushUserPythonOutputsForSession(sid);
				entry.pythonBusy = false;
				if (!entry.activePythonToolCalls?.size) {
					entry.activePythonCodePreview = undefined;
					entry.activePythonStartedAt = undefined;
					const statusPayload = {
						activeSessionId: sid,
						state: "idle",
						busy: false,
						agentBusy: Boolean(entry.agentBusy),
						kernelSource,
					};
					entry.lastKernelStatus = statusPayload;
					this.push("python.kernel_status", statusPayload, sid);
				}
				entry.busyStateVersion = (entry.busyStateVersion ?? 0) + 1;
			} else if (innerType === "agent_end" || innerType === "turn_end") {
				this.flushCoalescedUpdatesForSession(sid);
				if (innerType === "agent_end") {
					const hadActivePythonTools = (entry.activePythonToolCalls?.size ?? 0) > 0;
					entry.agentBusy = false;
					entry.activeToolCalls?.clear();
					entry.activePythonToolCalls?.clear();
					if (!entry.pythonBusy) {
						entry.activePythonCodePreview = undefined;
						entry.activePythonStartedAt = undefined;
						if (hadActivePythonTools) {
							const statusPayload = {
								activeSessionId: sid,
								state: "idle",
								busy: false,
								agentBusy: false,
								kernelSource,
							};
							entry.lastKernelStatus = statusPayload;
							this.push("python.kernel_status", statusPayload, sid);
						}
					}
					entry.busyStateVersion = (entry.busyStateVersion ?? 0) + 1;
				}
			}
			if (this.tryCoalesceSessionEvent(sid, event, false)) {
				return;
			}
		}
		const metaFields = buildSessionEventMetaFields(event);
		this.push("session.event", { activeSessionId: sid, ...event, ...metaFields }, sid);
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
					(typeof (e as unknown as Record<string, unknown>).agentId === "string" &&
						(e as unknown as Record<string, unknown>).agentId === trimmed) ||
					(typeof (e as unknown as Record<string, unknown>).rlmChildId === "string" &&
						(e as unknown as Record<string, unknown>).rlmChildId === trimmed)),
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
			const { entry } = await this.attachAndRegisterSingleFlight(client, targetActiveId);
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
		const sid = entry.activeSessionId ?? entry.key;
		entry.active = false;
		entry.agentBusy = false;
		entry.pythonBusy = false;
		entry.activeToolCalls?.clear();
		entry.activePythonToolCalls?.clear();
		entry.activePythonCodePreview = undefined;
		entry.activePythonStartedAt = undefined;
		entry.lastKernelStatus = undefined;
		entry.subscriptionId = 0;
		if (sid) this.clearCoalescedUpdatesForSession(sid);
		try {
			entry.unsubscribe();
		} catch {
			/* ignore */
		}
		entry.unsubscribe = () => {};
		if (entry.kernel) {
			void entry.kernel.shutdown().catch(() => undefined);
			entry.kernel = undefined;
		}
		void entry.connection.dispose().catch(() => undefined);
		this.removeSessionEntry(entry);
	}

	private retireEntriesForClient(targetClient: BridgeDaemonClient): void {
		for (const entry of [...new Set(this.sessions.values())]) {
			if (entry.client === targetClient || !entry.active) {
				if (this.primary === entry) this.primary = undefined;
				this.retirePrimaryBinding(entry);
			}
		}
	}

	private retireStaleEntries(options?: {
		keepPrimary?: boolean;
		keepActiveSessionId?: string;
		matchingClient?: BridgeDaemonClient;
	}): void {
		for (const entry of [...new Set(this.sessions.values())]) {
			const clientOk = !options?.matchingClient || !entry.client || entry.client === options.matchingClient;
			if (options?.keepPrimary && entry === this.primary && entry.active && clientOk) {
				continue;
			}
			if (
				options?.keepActiveSessionId &&
				entry.active &&
				clientOk &&
				this.isSessionIdMatch(entry, options.keepActiveSessionId)
			) {
				continue;
			}
			if (this.primary === entry) this.primary = undefined;
			this.retirePrimaryBinding(entry);
		}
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
			"list",
			"create",
			"list_saved_sessions",
			"delete_saved_session",
			"rename_saved_session",
			"roster_subscribe",
			"roster_unsubscribe",
			"shutdown",
			"restart",
			"prepare_update_restart",
			"list_agent_peers",
		]);
		if (!globalCommands.has(commandType)) {
			if (typeof command.activeSessionId === "string" && command.activeSessionId.trim()) {
				const resolvedActiveId = await this.resolveCanonicalActiveSessionId(command.activeSessionId, client);
				if (resolvedActiveId) {
					command.activeSessionId = resolvedActiveId;
				}
			} else if (command.activeSessionId === undefined) {
				if (typeof command.sessionId === "string" && command.sessionId.trim()) {
					const resolvedActiveId = await this.resolveCanonicalActiveSessionId(command.sessionId, client);
					if (resolvedActiveId) command.activeSessionId = resolvedActiveId;
				}
				if (command.activeSessionId === undefined && this.primary?.activeSessionId) {
					command.activeSessionId = this.primary.activeSessionId;
				}
			}
		}
		if (commandType === "prompt" || commandType === "prompt_and_wait") {
			command.streamingBehavior = resolveStreamingBehavior(command);
			if (command.queueIfBusy === undefined) command.queueIfBusy = true;
			// Never silently drop a prompt sent to a non-primary session id via daemon.raw.
			if (
				command.activeSessionId === this.primary?.activeSessionId &&
				typeof command.sessionId === "string" &&
				command.sessionId
			) {
				const known = this.findEntryByAnySessionId(command.sessionId);
				if (known?.activeSessionId && known.activeSessionId !== this.primary?.activeSessionId) {
					command.activeSessionId = known.activeSessionId;
				}
			}
		}
		const timeoutMs =
			typeof params.timeoutMs === "number"
				? params.timeoutMs
				: typeof command.timeoutMs === "number"
					? (command.timeoutMs as number)
					: commandType === "prompt_and_wait" || commandType === "wait_for_headless_completion"
						? -1
						: 60_000;
		delete command.timeoutMs;
		const res =
			timeoutMs < 0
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
			try {
				this.rosterClientUnsub();
			} catch {
				/* ignore */
			}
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
			const summaries = data.sessions.filter(isRecord).map((s) => s as unknown as SessionSummary);
			if (client === this.client || !this.client) {
				this.lastActiveSummaries = summaries;
			}
			return summaries;
		}
		return [];
	}

	private async resolveCanonicalActiveSessionId(id: string, client: BridgeDaemonClient): Promise<string | undefined> {
		const trimmed = id.trim();
		if (!trimmed) return undefined;
		const known = this.findEntryByAnySessionId(trimmed) ?? this.findInactiveEntryByAnySessionId(trimmed);
		if (known?.activeSessionId) return known.activeSessionId;
		for (const w of this.watchers.values()) {
			if (w.sessionId === trimmed || w.targetSessionId === trimmed) {
				return w.sessionId;
			}
		}
		const matchSummary = (summaries: SessionSummary[]): string | undefined => {
			const match = summaries.find((s) => {
				const rec = s as unknown as Record<string, unknown>;
				return (
					s.activeSessionId === trimmed ||
					s.sessionId === trimmed ||
					s.id === trimmed ||
					s.rlmChildId === trimmed ||
					(typeof rec.childId === "string" && rec.childId === trimmed) ||
					(typeof rec.agentId === "string" && rec.agentId === trimmed)
				);
			});
			return match?.activeSessionId;
		};
		const cached = matchSummary(this.lastActiveSummaries);
		if (cached) return cached;
		const summaries = await this.listActiveSummaries(client).catch(() => [] as SessionSummary[]);
		return matchSummary(summaries);
	}

	private findInactiveEntryByAnySessionId(id: string): SessionEntry | undefined {
		const trimmed = id.trim();
		if (!trimmed) return undefined;
		const direct = this.sessions.get(trimmed) ?? this.sessionAliases.get(trimmed);
		if (direct) return direct;
		return Array.from(new Set(this.sessions.values())).find(
			(e) =>
				e.activeSessionId === trimmed || e.sessionId === trimmed || e.key === trimmed || e.sessionFile === trimmed,
		);
	}

	private async sessionRename(params: Record<string, unknown>): Promise<unknown> {
		const name = requireString(params.name ?? params.sessionName, "name").trim();
		if (!name) {
			throw new BridgeError("invalid_params", "Session name cannot be empty");
		}
		const rawSid = asString(params.sessionId)?.trim() || asString(params.activeSessionId)?.trim() || undefined;
		const sessionPath = asString(params.sessionPath)?.trim() || undefined;

		if (rawSid) {
			const attached = this.findEntryByAnySessionId(rawSid);
			if (attached) {
				await attached.connection.setSessionName(name);
				return {
					renamed: true,
					sessionId: attached.activeSessionId,
					...(sessionPath ? { sessionPath } : {}),
					name,
				};
			}
			await this.ensureDaemon(this.primaryCwd);
			const client = await this.ensureClient();
			const canonical = await this.resolveCanonicalActiveSessionId(rawSid, client);
			if (canonical) {
				const resp = await client.request({ type: "set_session_name", activeSessionId: canonical, name }, 15_000);
				if (resp.success) {
					return {
						renamed: true,
						sessionId: canonical,
						...(sessionPath ? { sessionPath } : {}),
						name,
					};
				}
				const isMissingActive = /unknown active session|session not found|not active/i.test(resp.error ?? "");
				if (isMissingActive) {
					this.lastActiveSummaries = this.lastActiveSummaries.filter((s) => s.activeSessionId !== canonical);
				}
				if (!sessionPath || !isMissingActive) {
					unwrapDaemonData(resp);
				}
			}
			if (!sessionPath) {
				unwrapDaemonData(await client.request({ type: "set_session_name", activeSessionId: rawSid, name }, 15_000));
				return { renamed: true, sessionId: rawSid, name };
			}
		}

		if (sessionPath) {
			await this.ensureDaemon(this.primaryCwd);
			const client = await this.ensureClient();
			// Never stamp primary.activeSessionId onto rename_saved_session: the supervisor
			// resolves the owning worker (or offline saved file) from sessionPath directly.
			unwrapDaemonData(await client.request({ type: "rename_saved_session", sessionPath, name }, 15_000));
			return { renamed: true, sessionPath, name };
		}

		const entry = this.requireEntry(undefined);
		await entry.connection.setSessionName(name);
		return { renamed: true, sessionId: entry.activeSessionId, name };
	}

	private async agentAbort(params: Record<string, unknown>): Promise<unknown> {
		const rawSid =
			asString(params.sessionId)?.trim() ||
			asString(params.activeSessionId)?.trim() ||
			asString(params.agentId)?.trim() ||
			"";

		if (!rawSid) {
			if (!this.primary) {
				throw new BridgeError(
					"not_connected",
					"Daemon is not connected yet. Call daemon.start or daemon.connect first.",
				);
			}
			if (this.primary.active) {
				await this.primary.connection.abort();
				return { aborted: true };
			}
			if (this.primary.activeSessionId) {
				const client = await this.ensureClient();
				unwrapDaemonData(
					await client.request({ type: "abort", activeSessionId: this.primary.activeSessionId }, 15_000),
				);
				return { aborted: true, activeSessionId: this.primary.activeSessionId };
			}
			throw new BridgeError("not_connected", "Primary session is inactive and has no activeSessionId.");
		}

		// 1. Active attached entry -> use its direct connection.abort().
		let activeEntry = this.findEntryByAnySessionId(rawSid);
		if (!activeEntry) {
			activeEntry = Array.from(new Set(this.sessions.values())).find((e) => e.active && e.sessionFile === rawSid);
		}
		if (
			!activeEntry &&
			this.primary?.active &&
			(this.primary.activeSessionId === rawSid || this.primary.sessionId === rawSid)
		) {
			activeEntry = this.primary;
		}
		if (activeEntry?.active) {
			try {
				await activeEntry.connection.abort();
				return { aborted: true };
			} catch (err) {
				const msg = err instanceof Error ? err.message : String(err);
				if (activeEntry.active && !/disposed|closed|not connected/i.test(msg)) {
					throw err;
				}
			}
		}

		// 2. Fallback for watched-only, closed/inactive, or unattached daemon sessions:
		// resolve target activeSessionId from inactive entries, watchers, daemon list, or rawSid
		// and send `{ type: "abort", activeSessionId }` directly via daemon client.
		let targetActiveSessionId: string | undefined;
		const inactiveEntry = this.findInactiveEntryByAnySessionId(rawSid);
		if (inactiveEntry?.activeSessionId) {
			targetActiveSessionId = inactiveEntry.activeSessionId;
		}
		if (!targetActiveSessionId) {
			const directWatcher = this.watchers.get(`watch:${rawSid}`);
			if (directWatcher?.sessionId) {
				targetActiveSessionId = directWatcher.sessionId;
			} else {
				for (const w of this.watchers.values()) {
					if (w.sessionId === rawSid || w.targetSessionId === rawSid) {
						targetActiveSessionId = w.sessionId;
						break;
					}
				}
			}
		}
		const client = await this.ensureClient();
		if (!targetActiveSessionId) {
			try {
				const summaries = await this.listActiveSummaries(client);
				const canonRaw = canonicalPath(rawSid);
				const match = summaries.find(
					(s) =>
						s.activeSessionId === rawSid ||
						s.sessionId === rawSid ||
						s.id === rawSid ||
						s.rlmChildId === rawSid ||
						(s.sessionFile !== undefined && canonicalPath(s.sessionFile) === canonRaw),
				);
				if (match?.activeSessionId) {
					targetActiveSessionId = match.activeSessionId;
				}
			} catch {
				// Fall back to sending rawSid directly below.
			}
		}
		const finalActiveId = targetActiveSessionId || rawSid;
		unwrapDaemonData(await client.request({ type: "abort", activeSessionId: finalActiveId }, 15_000));
		return { aborted: true, activeSessionId: finalActiveId };
	}

	private requireEntry(sessionId?: unknown): SessionEntry {
		if (!this.primary) {
			throw new BridgeError(
				"not_connected",
				"Daemon is not connected yet. Call daemon.start or daemon.connect first.",
			);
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
		throw new BridgeError(
			"session_not_found",
			`Session is not attached in gui-host: ${sid}. Use session.open or session.watch first.`,
		);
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
		const sessionPathParam =
			typeof params.sessionPath === "string" && params.sessionPath.trim() ? params.sessionPath.trim() : undefined;
		const activeIdParam =
			(typeof params.activeSessionId === "string" && params.activeSessionId.trim()
				? params.activeSessionId.trim()
				: undefined) ??
			(typeof params.sessionId === "string" && params.sessionId.trim() ? params.sessionId.trim() : undefined) ??
			(typeof params.rlmChildId === "string" && params.rlmChildId.trim() ? params.rlmChildId.trim() : undefined);
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();
		// Check if already active in daemon.
		const active = await this.listActiveSummaries(client);
		let summary: SessionSummary | undefined;
		if (activeIdParam) {
			summary = active.find(
				(s) =>
					s.activeSessionId === activeIdParam ||
					s.sessionId === activeIdParam ||
					s.id === activeIdParam ||
					s.rlmChildId === activeIdParam,
			);
			if (!summary && !sessionPathParam) {
				throw new BridgeError(
					"session_not_found",
					`Active session ${activeIdParam} was not found on the connected daemon.`,
				);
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
			const { entry, reused } = await this.attachAndRegisterSingleFlight(client, targetActiveId);
			if (summary.rlmChildId) this.sessionAliases.set(summary.rlmChildId, entry);
			await this.initialSync(entry);
			if (params.setPrimary !== false) {
				this.primary = entry;
			}
			return {
				state: await entry.connection.getState(),
				activeSessionId: targetActiveId,
				...(reused ? { reused: true } : { attached: true }),
			};
		}
		const summaryFailed = Boolean(summary && (summary.workerState === "failed" || summary.statusLabel === "failed"));
		const summaryActiveId = summaryFailed && resolvedSessionPath ? undefined : summary?.activeSessionId;
		if (
			summaryActiveId &&
			this.primary &&
			(this.primary.activeSessionId === summaryActiveId || this.primary.key === summaryActiveId)
		) {
			if (summary?.rlmChildId) this.sessionAliases.set(summary.rlmChildId, this.primary);
			this.closeWatchersForSession(summaryActiveId, this.primary.sessionId);
			return {
				state: await this.primary.connection.getState(),
				activeSessionId: summaryActiveId,
				openedInPlace: true,
			};
		}
		// Open in a separate attached connection so other sessions stay alive.
		// If the matched worker is failed and we have a sessionPath, fall through to `create`
		// so the supervisor gets fresh launchEnv and reclaims/restarts the dead worker.
		let targetActiveId = summaryActiveId;
		if (!targetActiveId) {
			const createAgentDir = this.resolveSessionCreateAgentDir();
			summary = unwrapDaemonData(
				await client.request(
					{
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
					},
					60_000,
				),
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
		const { entry, reused } = await this.attachAndRegisterSingleFlight(client, targetActiveId);
		if (summary?.rlmChildId) this.sessionAliases.set(summary.rlmChildId, entry);
		await this.initialSync(entry);
		if (params.setPrimary !== false) {
			this.primary = entry;
		}
		const state = await entry.connection.getState();
		this.updateEntryMetadata(entry, state);
		return {
			state,
			activeSessionId: state.activeSessionId ?? targetActiveId,
			...(reused ? { reused: true } : {}),
		};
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
			await client.request(
				{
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
				},
				60_000,
			),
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
		const { entry } = await this.attachAndRegisterSingleFlight(client, created.activeSessionId);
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

	private async forkSessionFileAndOpen(options: {
		sourceFile: string;
		cwdParam?: string;
		sessionDirParam?: string;
		preferredLeafId?: string;
		setPrimary?: unknown;
	}): Promise<Record<string, unknown>> {
		const resolvedSource = resolveRealPathWithFallback(options.sourceFile);
		const targetSessionDir = options.sessionDirParam ?? dirname(resolvedSource);
		const sourceSm = SessionManager.open(resolvedSource, targetSessionDir);
		const sourceCwd = this.readSessionOriginalCwd(resolvedSource) ?? sourceSm.getCwd();
		const targetCwd = options.cwdParam ?? sourceCwd;
		const sameCwd = !options.cwdParam || canonicalPath(targetCwd) === canonicalPath(sourceCwd);

		let forkedPath: string | undefined;
		if (sameCwd) {
			const candidateLeafId =
				options.preferredLeafId && sourceSm.getEntry(options.preferredLeafId)
					? options.preferredLeafId
					: sourceSm.getLeafId();
			if (candidateLeafId) {
				const branched = sourceSm.createBranchedSession(candidateLeafId);
				if (branched && existsSync(branched)) {
					forkedPath = branched;
				}
			}
		}
		if (!forkedPath) {
			const forked = SessionManager.forkFrom(resolvedSource, targetCwd, targetSessionDir);
			forkedPath = forked.getSessionFile();
		}
		if (!forkedPath) {
			throw new BridgeError("daemon_error", `Failed to create forked session file from ${options.sourceFile}`);
		}
		const openParams: Record<string, unknown> = { sessionPath: forkedPath, cwd: targetCwd };
		if (options.setPrimary !== undefined) {
			openParams.setPrimary = options.setPrimary;
		}
		const opened = await this.sessionOpen(openParams);
		const openedRec = isRecord(opened) ? opened : { result: opened };
		const openedState = isRecord(openedRec.state) ? openedRec.state : undefined;
		return {
			...openedRec,
			...(typeof openedState?.sessionId === "string" ? { sessionId: openedState.sessionId } : {}),
			forkedFrom: options.sourceFile,
			sessionPath: forkedPath,
		};
	}

	private async sessionFork(params: Record<string, unknown>): Promise<unknown> {
		const sessionPathParam =
			typeof params.sessionPath === "string" && params.sessionPath.trim() ? params.sessionPath.trim() : undefined;
		const cwdParam = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : undefined;
		const entryIdParam =
			typeof params.entryId === "string" && params.entryId.trim() ? params.entryId.trim() : undefined;
		const sessionDirParam =
			typeof params.sessionDir === "string" && params.sessionDir.trim() ? params.sessionDir.trim() : undefined;
		const sidParam = asString(params.activeSessionId)?.trim() || asString(params.sessionId)?.trim() || undefined;
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();

		// Case A: explicit entryId -> fork live session at that entry via official AgentConnection.fork.
		if (entryIdParam) {
			let entry = sidParam ? this.findEntryByAnySessionId(sidParam) : this.primary;
			if (!entry && sidParam) {
				entry = await this.attachSessionById(sidParam, [sidParam]);
			}
			if (!entry) {
				entry = this.requireEntry(params.sessionId);
			}
			const prevState = await entry.connection.getState().catch(() => undefined);
			const prevSessionFile = entry.sessionFile ?? prevState?.sessionFile;
			const activeSessionId = entry.activeSessionId ?? prevState?.activeSessionId;
			const position = params.position === "before" ? "before" : "at";
			const res = await entry.connection.fork(entryIdParam, { position });
			if (res.cancelled) {
				return res;
			}
			const newState = await entry.connection.getState().catch(() => undefined);
			if (newState) {
				this.updateEntryMetadata(entry, newState);
			}
			const finalActiveId = newState?.activeSessionId ?? entry.activeSessionId ?? activeSessionId;
			if (finalActiveId) {
				this.sessionDedup.delete(finalActiveId);
			}
			const finalSessionId = newState?.sessionId ?? entry.sessionId;
			const finalSessionPath = newState?.sessionFile ?? entry.sessionFile;
			return {
				...res,
				forkedAtEntryId: entryIdParam,
				...(finalActiveId ? { activeSessionId: finalActiveId } : {}),
				...(finalSessionId ? { sessionId: finalSessionId } : {}),
				...(finalSessionPath ? { sessionPath: finalSessionPath } : {}),
				...(prevSessionFile ? { forkedFrom: prevSessionFile } : {}),
				...(newState ? { state: newState } : {}),
			};
		}

		// Resolve source session metadata without requiring primary attachment so saved or watched sessions fork cleanly.
		let entry = sidParam ? this.findEntryByAnySessionId(sidParam) : !sessionPathParam ? this.primary : undefined;
		const state = entry ? await entry.connection.getState().catch(() => undefined) : undefined;
		let summary: SessionSummary | undefined;
		if (!entry && (sidParam || sessionPathParam)) {
			const active = await this.listActiveSummaries(client).catch(() => [] as SessionSummary[]);
			const canonParam = sessionPathParam ? canonicalPath(sessionPathParam) : undefined;
			summary = active.find(
				(s) =>
					(sidParam &&
						(s.activeSessionId === sidParam ||
							s.sessionId === sidParam ||
							s.id === sidParam ||
							s.rlmChildId === sidParam)) ||
					(canonParam && s.sessionFile && canonicalPath(s.sessionFile) === canonParam),
			);
			if (summary?.activeSessionId) {
				entry = this.findEntryByAnySessionId(summary.activeSessionId);
			}
		}
		const sourceActiveId = entry?.activeSessionId ?? state?.activeSessionId ?? summary?.activeSessionId;
		const sourceSessionFile = sessionPathParam ?? state?.sessionFile ?? entry?.sessionFile ?? summary?.sessionFile;
		const sourceCwd = cwdParam ?? state?.cwd ?? entry?.cwd ?? summary?.cwd;

		// Case B & C (persisted source file): branch into a brand-new JSONL file and open it as an independent
		// active session so the original session keeps its own activeSessionId, kernel, and event stream untouched.
		if (sourceSessionFile && existsSync(resolveRealPathWithFallback(sourceSessionFile))) {
			let preferredLeafId: string | undefined;
			if (sourceActiveId) {
				try {
					const treeRes = unwrapDaemonData(
						await client.request({ type: "get_session_tree", activeSessionId: sourceActiveId }, 5_000),
					);
					if (isRecord(treeRes) && typeof treeRes.leafId === "string" && treeRes.leafId.trim()) {
						preferredLeafId = treeRes.leafId.trim();
					}
				} catch {
					// Fall back to the file's latest leaf when tree lookup is unavailable.
				}
			}
			return this.forkSessionFileAndOpen({
				sourceFile: sourceSessionFile,
				cwdParam: sourceCwd,
				sessionDirParam,
				preferredLeafId,
				setPrimary: params.setPrimary,
			});
		}

		// Fallback for unpersisted/in-memory active sessions that have no file on disk yet.
		if (entry && sourceActiveId) {
			let targetEntryId: string | undefined;
			try {
				const treeRes = unwrapDaemonData(
					await client.request({ type: "get_session_tree", activeSessionId: sourceActiveId }, 5_000),
				);
				if (isRecord(treeRes) && typeof treeRes.leafId === "string" && treeRes.leafId.trim()) {
					targetEntryId = treeRes.leafId.trim();
				}
			} catch {
				/* ignore */
			}
			if (targetEntryId) {
				const res = await entry.connection.fork(targetEntryId, { position: "at" });
				const newState = await entry.connection.getState().catch(() => undefined);
				if (newState) {
					this.updateEntryMetadata(entry, newState);
				}
				const finalActiveId = newState?.activeSessionId ?? entry.activeSessionId ?? sourceActiveId;
				this.sessionDedup.delete(finalActiveId);
				return {
					...res,
					forkedAtEntryId: targetEntryId,
					activeSessionId: finalActiveId,
					...((newState?.sessionId ?? entry.sessionId)
						? { sessionId: newState?.sessionId ?? entry.sessionId }
						: {}),
					...((newState?.sessionFile ?? entry.sessionFile)
						? { sessionPath: newState?.sessionFile ?? entry.sessionFile }
						: {}),
					...(newState ? { state: newState } : {}),
				};
			}
			// Brand-new empty draft with no entries on disk yet: open an independent sibling session without
			// retiring the original session entry.
			const created = await this.sessionNew({ cwd: sourceCwd ?? this.primaryCwd, setPrimary: false });
			if (params.setPrimary !== false && isRecord(created) && typeof created.activeSessionId === "string") {
				const createdEntry = this.findEntryByAnySessionId(created.activeSessionId);
				if (createdEntry) this.primary = createdEntry;
			}
			return created;
		}
		throw new BridgeError(
			"invalid_params",
			"session.fork could not resolve an active session or sessionPath to fork",
		);
	}

	private async sessionWatch(params: Record<string, unknown>): Promise<unknown> {
		const sessionId = requireString(params.sessionId, "sessionId");
		// Reuse an attached entry if it matches by activeSessionId, persistent sessionId,
		// map key, or shared alias (e.g. entry.sessionId === sessionId).
		const existingEntry = this.findEntryByAnySessionId(sessionId);
		if (existingEntry || this.attachInFlight.has(sessionId)) {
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
			const match = summaries.find(
				(s) => s.activeSessionId === sessionId || s.sessionId === sessionId || s.rlmChildId === sessionId,
			);
			if (match?.activeSessionId) targetActiveId = match.activeSessionId;
		} catch {
			/* keep raw sessionId */
		}
		// Re-check after async lookup in case an entry, in-flight attach, or watcher appeared concurrently.
		const attachedNow = this.findEntryByAnySessionId(sessionId) ?? this.findEntryByAnySessionId(targetActiveId);
		if (attachedNow || this.attachInFlight.has(sessionId) || this.attachInFlight.has(targetActiveId)) {
			this.closeWatchersForSession(sessionId, targetActiveId);
			return { watching: true, sessionId, reusedPrimary: true };
		}
		if (this.watchers.has(key) || [...this.watchers.values()].some((w) => w.sessionId === targetActiveId)) {
			return { watching: true, sessionId, alreadyWatching: true };
		}
		const existingWatch = this.watchInFlight.get(targetActiveId);
		if (existingWatch) {
			await existingWatch;
			if (
				this.findEntryByAnySessionId(sessionId) ||
				this.findEntryByAnySessionId(targetActiveId) ||
				this.attachInFlight.has(sessionId) ||
				this.attachInFlight.has(targetActiveId)
			) {
				return { watching: true, sessionId, reusedPrimary: true };
			}
			return { watching: true, sessionId, alreadyWatching: true };
		}
		let watchPromise: Promise<unknown> | undefined;
		const createdWatch = (async (): Promise<unknown> => {
			const primary = this.primary;
			if (!primary) throw new BridgeError("not_connected", "Connect to daemon before watching sessions");
			const watcher = await primary.connection.watchSession(targetActiveId);
			if (!watcher) throw new BridgeError("session_not_found", `Cannot watch session ${sessionId}`);
			const canonicalId = targetActiveId;
			// Re-check after watchSession await so concurrent watch/attach calls never leak a duplicate watcher.
			if (this.watchInFlight.get(targetActiveId) !== watchPromise) {
				if (watcher.close) void watcher.close().catch(() => undefined);
				return { watching: false, sessionId };
			}
			if (
				this.findEntryByAnySessionId(sessionId) ||
				this.findEntryByAnySessionId(canonicalId) ||
				this.attachInFlight.has(sessionId) ||
				this.attachInFlight.has(canonicalId)
			) {
				if (watcher.close) void watcher.close().catch(() => undefined);
				return { watching: true, sessionId, reusedPrimary: true };
			}
			if (this.watchers.has(key) || [...this.watchers.values()].some((w) => w.sessionId === canonicalId)) {
				if (watcher.close) void watcher.close().catch(() => undefined);
				return { watching: true, sessionId, alreadyWatching: true };
			}
			const unsubscribe = watcher.subscribe((event: AgentConnectionEvent) => {
				// If any attached entry now covers this session, skip watcher streaming events
				// and close the watcher so it cannot resume delivering later.
				const hasPrimarySub =
					this.findEntryByAnySessionId(sessionId) ??
					this.findEntryByAnySessionId(canonicalId) ??
					Array.from(new Set(this.sessions.values())).some(
						(e) =>
							e.active &&
							(e.activeSessionId === sessionId || e.sessionId === sessionId || e.key === canonicalId),
					);
				if (hasPrimarySub && event.type !== "extension_ui_request") {
					const rec = this.watchers.get(key);
					if (rec) this.closeWatcherRecord(key, rec);
					return;
				}
				if (isDuplicateSessionEvent(this.getSessionDedupState(canonicalId), event)) return;
				if (event.type === "extension_ui_request") {
					this.push(
						"extension_ui_request",
						{ ...event.request, sessionId: canonicalId, watched: true },
						canonicalId,
					);
				} else if (event.type !== "session_resynced" && event.type !== "session_replaced") {
					if (event.type === "session_event" && isRecord(event.event)) {
						const inner = event.event as unknown as Record<string, unknown>;
						const innerType = typeof inner.type === "string" ? inner.type : "";
						if (innerType === "tool_execution_end") {
							const tcId =
								typeof inner.toolCallId === "string" && inner.toolCallId ? inner.toolCallId : undefined;
							this.flushToolUpdateForCall(canonicalId, tcId);
						} else if (innerType === "user_python_end") {
							this.flushUserPythonOutputsForSession(canonicalId);
						} else if (innerType === "agent_end" || innerType === "turn_end") {
							this.flushCoalescedUpdatesForSession(canonicalId);
						}
						if (this.tryCoalesceSessionEvent(canonicalId, event, true)) {
							return;
						}
					}
					const metaFields = buildSessionEventMetaFields(event);
					// Never emit watched events under a persistent sessionId that differs from activeSessionId:
					// Rust routes by sessionId, and mismatched ids drop or misroute deltas.
					this.push(
						"session.event",
						{ activeSessionId: canonicalId, ...event, ...metaFields, watched: true },
						canonicalId,
					);
				}
			});
			this.watchers.set(key, {
				connectionId: key,
				sessionId: canonicalId,
				targetSessionId: sessionId,
				unsubscribe: () => {
					try {
						unsubscribe();
					} catch {
						/* ignore */
					}
				},
				close: watcher.close,
			});
			return { watching: true, sessionId };
		})();
		watchPromise = createdWatch;
		this.watchInFlight.set(targetActiveId, createdWatch);
		try {
			return await createdWatch;
		} finally {
			if (this.watchInFlight.get(targetActiveId) === createdWatch) {
				this.watchInFlight.delete(targetActiveId);
			}
		}
	}

	private async sessionUnwatch(params: Record<string, unknown>): Promise<unknown> {
		const sessionId = requireString(params.sessionId, "sessionId");
		const key = `watch:${sessionId}`;
		const w = this.watchers.get(key);
		if (w) {
			this.watchers.delete(key);
			try {
				w.unsubscribe();
			} catch {
				/* ignore */
			}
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
			return (
				resolveIsolatedDesktopSessionDir({ ...process.env, PA_DAEMON_SOCKET: this.socketPath }) ||
				joinPath(desktopDir, "sessions")
			);
		}
		if (isDesktopDaemonMode(process.env)) return undefined;
		return resolveDesktopSessionDir();
	}

	private collectLaunchEnvForCurrentSocket(): Record<string, string> {
		return collectDaemonLaunchEnv(daemonEnvForSocket(this.socketPath, process.env));
	}

	private async ensureEntryStreaming(entry: SessionEntry): Promise<SessionEntry> {
		try {
			await entry.connection.flushBufferedSessionEvents?.();
		} catch {
			/* ignore */
		}
		return entry;
	}

	private async resolveEntryForSessionControl(params: Record<string, unknown>): Promise<SessionEntry> {
		const ids = this.collectSessionTargetIds(params);
		const rawSid = ids[0] ?? params.sessionId ?? params.activeSessionId;
		try {
			return this.ensureEntryStreaming(this.requireEntry(rawSid));
		} catch (firstErr) {
			if (typeof rawSid !== "string" || !rawSid.trim()) throw firstErr;
			const sid = rawSid.trim();
			// Try to attach the target session on demand (e.g. watched-only pane or subagent not yet attached in GUI).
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
						if (match?.rlmChildId) this.sessionAliases.set(match.rlmChildId, already);
						return this.ensureEntryStreaming(already);
					}
					const { entry } = await this.attachAndRegisterSingleFlight(client, targetActiveId);
					if (match?.sessionId) entry.sessionId = match.sessionId;
					this.indexSessionEntryAliases(entry);
					if (match?.rlmChildId) this.sessionAliases.set(match.rlmChildId, entry);
					this.sessionAliases.set(sid, entry);
					this.closeWatchersForSession(targetActiveId, entry.sessionId, sid);
					// Attached connections use deferSessionEvents=true; flush immediately after replacing any watcher
					// so the pane continues receiving live session events instead of stalling in deferred buffering.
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

	private async resolveEntryForPrompt(params: Record<string, unknown>): Promise<SessionEntry> {
		return this.resolveEntryForSessionControl(params);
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
		const models =
			catalog?.models ?? (entry.connection.getAvailableModels ? await entry.connection.getAvailableModels() : []);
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
		const entry = await this.resolveEntryForSessionControl(params);
		const model = await this.applyModel(entry, modelRef);
		const state = await entry.connection.getState().catch(() => undefined);
		const enrichedModel = withSupportedThinkingLevels(model);
		return {
			model: enrichedModel,
			...(state?.thinkingLevel ? { thinkingLevel: state.thinkingLevel } : {}),
			availableThinkingLevels: state?.availableThinkingLevels ?? enrichedModel.supportedThinkingLevels,
			...(entry.activeSessionId ? { activeSessionId: entry.activeSessionId } : {}),
		};
	}

	private parseThinking(level: string): ThinkingLevel {
		const normalized = level.toLowerCase() as ThinkingLevel;
		if (!THINKING_LEVELS.includes(normalized)) {
			throw new BridgeError(
				"invalid_params",
				`Invalid thinking level "${level}". Supported: ${THINKING_LEVELS.join(", ")}`,
			);
		}
		return normalized;
	}

	private async thinkingSet(params: Record<string, unknown>): Promise<unknown> {
		const level = requireString(params.level ?? params.thinkingLevel, "level");
		const requested = this.parseThinking(level);
		const entry = await this.resolveEntryForSessionControl(params);
		await entry.connection.setThinkingLevel(requested);
		const state = await entry.connection.getState().catch(() => undefined);
		const effective = state?.thinkingLevel ?? requested;
		return {
			thinkingLevel: effective,
			requestedLevel: requested,
			clamped: state !== undefined && effective !== requested,
			...(state?.availableThinkingLevels ? { availableThinkingLevels: state.availableThinkingLevels } : {}),
			...(entry.activeSessionId ? { activeSessionId: entry.activeSessionId } : {}),
		};
	}

	private resolveActiveAgentDir(): string {
		const desktopDir = desktopAgentDirForSocket(this.socketPath, process.env);
		if (desktopDir) return desktopDir;
		if (isDesktopDaemonMode(process.env)) return getAgentDir();
		return resolveDesktopAgentDir();
	}

	private settingsStoreHooks(): SettingsStoreHooks {
		return {
			agentDir: this.resolveActiveAgentDir(),
			refreshCatalog: async () => {
				const client = await this.ensureClient();
				const sessionIds = new Set<string>();
				if (this.primary?.activeSessionId) sessionIds.add(this.primary.activeSessionId);
				for (const entry of this.sessions.values()) {
					if (entry.activeSessionId) sessionIds.add(entry.activeSessionId);
				}
				if (sessionIds.size === 0) return;
				await Promise.allSettled(
					[...sessionIds].map((activeSessionId) =>
						client.request({ type: "get_model_catalog", activeSessionId } as { type: string }, 15_000),
					),
				);
			},
		};
	}

	private async providersListDesktop(): Promise<Record<string, unknown>> {
		const agentDir = this.resolveActiveAgentDir();
		const result = await listProviders({ agentDir });
		return { ...result, settings: await readDesktopSettingsFromDisk({ agentDir }) };
	}

	private async settingsGetDesktop(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const agentDir = this.resolveActiveAgentDir();
		const scope = params.scope === "project" ? "project" : "global";
		const cwdParam = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : undefined;
		const resolvedCwd = cwdParam ? resolvePath(cwdParam) : this.primaryCwd;
		const filePath =
			scope === "project" ? joinPath(resolvedCwd, ".prime", "settings.json") : joinPath(agentDir, "settings.json");
		let settings: Record<string, unknown> = {};
		try {
			const { SettingsManager } = await import("../../coding-agent/src/core/settings-manager.js");
			const sm = SettingsManager.create(resolvedCwd, agentDir);
			settings = structuredClone(
				scope === "project" ? sm.getProjectSettings() : sm.getGlobalSettings(),
			) as unknown as Record<string, unknown>;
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
				const stRes = await client
					.request({ type: "get_connection_state", activeSessionId: sid } as { type: string }, 4000)
					.catch(() => undefined);
				if (stRes?.success && isRecord(stRes.data)) {
					for (const k of [
						"thinkingLevel",
						"availableThinkingLevels",
						"steeringMode",
						"followUpMode",
						"autoCompactionEnabled",
					]) {
						if (stRes.data[k] !== undefined) daemonInfo[k] = stRes.data[k];
					}
				}
			}
		} catch {
			/* daemon fields optional when disconnected */
		}
		return { settings, path: filePath, scope, daemon: daemonInfo };
	}

	private async settingsSetDesktop(params: Record<string, unknown>): Promise<Record<string, unknown>> {
		const key = requireString(params.key, "key");
		const value = params.value;
		const scope = params.scope === "project" ? "project" : "global";
		const agentDir = this.resolveActiveAgentDir();
		const cwdParam = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd : undefined;
		const resolvedCwd = cwdParam ? resolvePath(cwdParam) : this.primaryCwd;
		const filePath =
			scope === "project" ? joinPath(resolvedCwd, ".prime", "settings.json") : joinPath(agentDir, "settings.json");
		const effectiveKey = key === "retryEnabled" ? "retry.enabled" : key;
		await withSettingsWriteLock(async () => {
			const current = await readJsonRecordStrict(filePath, "settings.json");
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
				} else if (
					(effectiveKey === "compaction.enabled" || effectiveKey === "autoCompactionEnabled") &&
					typeof value === "boolean"
				) {
					await sendCmd("set_auto_compaction", { enabled: value }).catch((e) => appliedErrors.push(String(e)));
				}
			}
		} catch {
			/* offline save is fine */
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

	private async modelsList(): Promise<unknown> {
		const entry = this.requireEntry(undefined);
		if (entry.connection.getModelCatalog) {
			const catalog = await entry.connection.getModelCatalog();
			return { ...catalog, models: catalog.models.map(withSupportedThinkingLevels) };
		}
		if (entry.connection.getAvailableModels) {
			const models = await entry.connection.getAvailableModels();
			return { models: models.map(withSupportedThinkingLevels) };
		}
		return { models: [] };
	}

	private async slashExecute(params: Record<string, unknown>): Promise<unknown> {
		const rawCommand = requireString(params.command, "command").trim();
		const cleanInput = rawCommand.startsWith("/") ? rawCommand : `/${rawCommand}`;
		const spaceIdx = cleanInput.search(/\s/);
		const rawName = spaceIdx === -1 ? cleanInput.slice(1) : cleanInput.slice(1, spaceIdx);
		const inlineArgs = spaceIdx === -1 ? "" : cleanInput.slice(spaceIdx).trim();
		const argsStr =
			params.args !== undefined
				? typeof params.args === "string"
					? params.args
					: JSON.stringify(params.args)
				: inlineArgs;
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
				return {
					handled: "rpc",
					command: name,
					result: await this.modelSet({ model: argsStr, sessionId: params.sessionId }),
				};
			}
			case "effort":
			case "thinking": {
				if (!argsStr) {
					const st = await entry.connection.getState();
					return {
						handled: "rpc",
						command: "effort",
						result: { thinkingLevel: st.thinkingLevel, available: st.availableThinkingLevels },
					};
				}
				return {
					handled: "rpc",
					command: name,
					result: await this.thinkingSet({ level: argsStr, sessionId: params.sessionId }),
				};
			}
			case "new":
			case "clear":
				return { handled: "rpc", command: "new", result: await entry.connection.newSession() };
			case "fork": {
				if (!argsStr && !params.entryId)
					throw new BridgeError("invalid_params", "/fork requires an entry id or session path");
				if (argsStr && argsStr.endsWith(".jsonl")) {
					return { handled: "rpc", command: "fork", result: await this.sessionFork({ sessionPath: argsStr }) };
				}
				const targetEntryId = argsStr || String(params.entryId);
				return {
					handled: "rpc",
					command: "fork",
					result: await this.sessionFork({
						sessionId: entry.activeSessionId ?? params.sessionId,
						entryId: targetEntryId,
						position: params.position === "at" ? "at" : "before",
					}),
				};
			}
			case "resume": {
				if (!argsStr)
					return { handled: "rpc", command: "resume", result: await this.hub.handle("sessions.list", {}) };
				return { handled: "rpc", command: "resume", result: await this.sessionOpen({ sessionPath: argsStr }) };
			}
			case "name":
			case "rename":
				if (!argsStr)
					return {
						handled: "rpc",
						command: "name",
						result: { name: (await entry.connection.getState()).sessionName },
					};
				await entry.connection.setSessionName(argsStr);
				return { handled: "rpc", command: "name", result: { name: argsStr } };
			case "export": {
				let parsed: ReturnType<typeof parseExportSlashCommandOptions>;
				try {
					parsed = parseExportSlashCommandOptions(argsStr);
				} catch (err) {
					throw new BridgeError("invalid_params", err instanceof Error ? err.message : String(err));
				}
				if (parsed.isBundle) {
					const state = await entry.connection.getState();
					const sessionPath = entry.sessionFile || state.sessionFile;
					if (entry.connection.exportSessionBundle) {
						const result = await entry.connection.exportSessionBundle({
							...(sessionPath ? { sessionPath } : {}),
							...(parsed.outputPath ? { outputPath: parsed.outputPath } : {}),
							includeKernelState: parsed.includeKernelState,
							includeSubagents: parsed.includeSubagents,
						});
						return {
							handled: "rpc",
							command: "export",
							result: { ...result, path: result.outputPath, format: "bundle" },
						};
					}
					if (!sessionPath) {
						throw new BridgeError("export_failed", "Current session has no persisted session file to export");
					}
					const result = await this.hub.sessionExport({
						sessionPath,
						format: "bundle",
						...(parsed.outputPath ? { outputPath: parsed.outputPath } : {}),
						includeKernelState: parsed.includeKernelState,
						includeSubagents: parsed.includeSubagents,
					});
					return {
						handled: "rpc",
						command: "export",
						result: { ...result, path: result.outputPath },
					};
				}
				if (parsed.outputPath?.toLowerCase().endsWith(".jsonl")) {
					return {
						handled: "rpc",
						command: "export",
						result: { path: await entry.connection.exportToJsonl(parsed.outputPath) },
					};
				}
				return {
					handled: "rpc",
					command: "export",
					result: { path: await entry.connection.exportToHtml(parsed.outputPath) },
				};
			}
			case "import": {
				let parsed: ReturnType<typeof parseImportSlashCommandOptions>;
				try {
					parsed = parseImportSlashCommandOptions(argsStr);
				} catch (err) {
					throw new BridgeError("invalid_params", err instanceof Error ? err.message : String(err));
				}
				if (!parsed.inputPath) {
					throw new BridgeError(
						"invalid_params",
						"Usage: /import <path> [--cwd <dir>] [--include-kernel] [--preserve-ids]",
					);
				}
				const expandedInput =
					parsed.inputPath === "~"
						? homedir()
						: parsed.inputPath.startsWith("~/") || parsed.inputPath.startsWith("~\\")
							? joinPath(homedir(), parsed.inputPath.slice(2))
							: parsed.inputPath;
				const resolvedInput = resolvePath(expandedInput);
				const isBundle = parsed.hasBundleFlags || (await isSessionBundleFile(resolvedInput));
				if (isBundle) {
					const isolatedSessionDir = desktopSessionDirForSocket(this.socketPath);
					const viaConnection = Boolean(entry.connection.importSessionBundle);
					const imported = entry.connection.importSessionBundle
						? await entry.connection.importSessionBundle({
								inputPath: resolvedInput,
								...(isolatedSessionDir ? { sessionDir: isolatedSessionDir } : {}),
								...(parsed.cwdOverride ? { cwdOverride: parsed.cwdOverride } : {}),
								idPolicy: parsed.idPolicy,
								includeKernelState: parsed.includeKernelState,
							})
						: await this.hub.sessionImport({
								inputPath: resolvedInput,
								...(parsed.cwdOverride ? { cwdOverride: parsed.cwdOverride } : {}),
								idPolicy: parsed.idPolicy,
								includeKernelState: parsed.includeKernelState,
							});
					const importedPath = typeof imported.sessionPath === "string" ? imported.sessionPath : "";
					if (viaConnection && importedPath) {
						this.push("sessions.changed", {
							reason: "import",
							sessionId: imported.sessionId,
							sessionPath: importedPath,
							daemonSocket: this.socketPath,
						});
						this.push("roster.update", { changed: [] });
					}
					const switched = importedPath
						? await entry.connection.switchSession(importedPath, {
								...(parsed.cwdOverride ? { cwdOverride: parsed.cwdOverride } : {}),
							})
						: { cancelled: false };
					return {
						handled: "rpc",
						command: "import",
						result: { ...imported, cancelled: switched.cancelled },
					};
				}
				return {
					handled: "rpc",
					command: "import",
					result: await entry.connection.importFromJsonl(parsed.inputPath, parsed.cwdOverride),
				};
			}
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
				return {
					handled: "rpc",
					command: name,
					result: await entry.connection.setRlmMaxDepth(depth, { global: tokens.includes("--global") }),
				};
			}
			case "btw":
			case "side": {
				if (!argsStr) throw new BridgeError("invalid_params", "/btw requires a question");
				await entry.connection.startSideQuestion(`side-${Date.now()}`, argsStr);
				return { handled: "rpc", command: "btw", started: true };
			}
			case "tier":
				if (!entry.connection.setServiceTier || !argsStr) {
					throw new BridgeError(
						"unsupported_command",
						`Slash command /${name} cannot be executed headlessly with current arguments`,
					);
				}
				await entry.connection.setServiceTier(argsStr as "default" | "flex" | "priority" | "auto");
				return { handled: "rpc", command: "tier", result: { serviceTier: argsStr } };
			default: {
				// Check if it is an extension/prompt/skill command returned by getCommands.
				const commands = entry.connection.getCommands
					? ((await entry.connection.getCommands()) as { name: string }[])
					: [];
				const isExtensionCmd =
					Array.isArray(commands) && commands.some((c) => c.name === rawName || c.name === name);
				if (isExtensionCmd) {
					await entry.connection.prompt(`/${name}${argsStr ? ` ${argsStr}` : ""}`, slashPromptOpts);
					return { handled: "prompt", command: name };
				}
				// UI-only commands (settings, theme, scoped-models, share, copy, quit, etc.):
				throw new BridgeError(
					"unsupported_command",
					`Slash command /${name} is UI-only or not supported over the bridge`,
				);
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
						joinPath(
							dirname(entry.sessionFile),
							"..",
							"..",
							"session-artifacts",
							entry.sessionId ?? "",
							"kernel-state.dill",
						),
						joinPath(
							dirname(entry.sessionFile),
							"..",
							"session-artifacts",
							entry.sessionId ?? "",
							"kernel-state.dill",
						),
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

	private normalizeDaemonExecuteResult(
		data: unknown,
		durationMs: number,
	): { run: Omit<RawCodeRun, "kernelSource">; abortedTimeout: boolean } {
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
				const b64 =
					typeof a.data === "string" ? a.data : typeof a.dataBase64 === "string" ? a.dataBase64 : undefined;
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
		const abortedTimeout =
			rec.status === "aborted" &&
			((isRecord(rec.error) && rec.error.ename === "TimeoutError") ||
				(error !== undefined && DaemonBridge.isTimeoutError(undefined, error)));
		return {
			run: {
				stdout,
				stderr,
				...(resultRepr !== undefined ? { resultRepr } : {}),
				...(inspectPayloads.length > 0 ? { inspectPayloads } : {}),
				...(images.length > 0 ? { images } : {}),
				durationMs: typeof rec.durationMs === "number" ? rec.durationMs : durationMs,
				...(error !== undefined ? { error } : {}),
			},
			abortedTimeout,
		};
	}

	private isUnknownCommandFailure(response: { success: boolean; error?: string }): boolean {
		if (response.success) return false;
		return DaemonBridge.isUnsupportedDaemonCommandMessage(response.error ?? "");
	}

	private static isUnsupportedDaemonCommandMessage(msg: string): boolean {
		return /unknown\s+(daemon\s+)?command|unrecognized\s+command|unsupported\s+(command|type)|command\s+(type\s+)?not\s+(supported|recognized)|not\s+support.*execute_python|execute_python.*not\s+support/i.test(
			msg,
		);
	}

	private static isKernelBusyMessage(msg: string): boolean {
		return /kernel\s+is\s+busy|kernel_busy/i.test(msg);
	}

	private static isTimeoutError(error: unknown, msg: string): boolean {
		if (error instanceof BridgeError && error.code === "timeout") return true;
		return /\btimed?\s*out\b/i.test(msg);
	}

	private isEntryBusyForSilentInspect(entry: SessionEntry): boolean {
		return Boolean(entry.pythonBusy || (entry.activePythonToolCalls && entry.activePythonToolCalls.size > 0));
	}

	private isInspectOutputTruncationError(err: unknown, run: RawCodeRun): boolean {
		if (err instanceof SyntaxError) {
			return true;
		}
		if (
			err &&
			typeof err === "object" &&
			typeof (err as NodeJS.ErrnoException).code === "string" &&
			(err as NodeJS.ErrnoException).code!.startsWith("Z_")
		) {
			return true;
		}
		if (err instanceof BridgeError && err.code === "python_error" && /^Missing JSON markers/i.test(err.message)) {
			const hasStartMarker =
				run.stdout.includes("__PA_JSON_BEGIN__") ||
				run.stdout.includes("__PA_B64_BEGIN__") ||
				(run.inspectPayloads?.length ?? 0) > 0;
			return hasStartMarker || run.stdout.length >= 32_768;
		}
		return false;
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
		options?: { failIfBusy?: boolean },
	): Promise<RawCodeRun> {
		const failIfBusy = options?.failIfBusy === true;
		if (failIfBusy && this.isEntryBusyForSilentInspect(entry)) {
			throw new BridgeError("kernel_busy", "Kernel is busy executing another Python cell");
		}
		const validTimeoutMs = normalizeTimeoutMs(timeoutMs);
		if (entry.daemonPythonSupported !== false) {
			const client = await this.ensureClient();
			const activeSessionId = entry.activeSessionId;
			if (!activeSessionId) {
				throw new BridgeError("session_not_found", "Target session has no activeSessionId");
			}
			const startedAt = Date.now();
			const runId = `gui-py-${randomUUID()}`;
			const supportsScopedAbort =
				typeof client.supportsServerCapability === "function"
					? client.supportsServerCapability("scoped_python_abort")
					: true;
			const rpcTimeoutMs =
				validTimeoutMs !== undefined
					? supportsScopedAbort
						? addTimeoutGrace(validTimeoutMs)
						: validTimeoutMs
					: undefined;
			let daemonTimedOutCleanly = false;
			try {
				const execCmd: Record<string, unknown> & { type: string } = {
					type: "execute_python",
					activeSessionId,
					code,
					silent: true,
					runId,
					...(validTimeoutMs !== undefined ? { timeoutMs: validTimeoutMs } : {}),
					...(failIfBusy ? { failIfBusy: true } : {}),
				};
				const response = await client.request(execCmd, rpcTimeoutMs);
				if (response.success) {
					entry.daemonPythonSupported = true;
					const { run: norm, abortedTimeout } = this.normalizeDaemonExecuteResult(
						response.data,
						Date.now() - startedAt,
					);
					if (failIfBusy && norm.error && DaemonBridge.isKernelBusyMessage(norm.error)) {
						throw new BridgeError("kernel_busy", norm.error);
					}
					if (abortedTimeout && norm.error) {
						daemonTimedOutCleanly = true;
						throw new BridgeError("timeout", norm.error);
					}
					return {
						...norm,
						kernelSource: "daemon",
					};
				}
				if (DaemonBridge.isKernelBusyMessage(response.error ?? "")) {
					throw new BridgeError("kernel_busy", response.error || "Kernel is busy");
				}
				if (this.isUnknownCommandFailure(response)) {
					entry.daemonPythonSupported = false;
					this.push("python.kernel_source_changed", { kernelSource: "fallback-isolated" }, activeSessionId);
				} else {
					throw new BridgeError("daemon_error", response.error ?? "execute_python failed");
				}
			} catch (error) {
				if (error instanceof BridgeError && error.code === "kernel_busy") {
					throw error;
				}
				const msg = error instanceof Error ? error.message : String(error);
				if (DaemonBridge.isTimeoutError(error, msg)) {
					if (!daemonTimedOutCleanly && supportsScopedAbort) {
						void client.request({ type: "abort_python", activeSessionId, runId }, 5_000).catch(() => undefined);
					}
					throw error instanceof BridgeError && error.code === "timeout" ? error : new BridgeError("timeout", msg);
				}
				// Only fall back on unknown-command rejections (or capability errors), not execution bugs.
				if (
					error instanceof BridgeError &&
					error.code === "daemon_error" &&
					!DaemonBridge.isUnsupportedDaemonCommandMessage(error.message)
				) {
					throw error;
				}
				if (DaemonBridge.isKernelBusyMessage(msg)) {
					throw new BridgeError("kernel_busy", msg);
				}
				if (
					(isRecord(error) && typeof error.name === "string" && /CapabilityUnavailable/.test(error.name)) ||
					DaemonBridge.isUnsupportedDaemonCommandMessage(msg)
				) {
					entry.daemonPythonSupported = false;
					this.push("python.kernel_source_changed", { kernelSource: "fallback-isolated" }, activeSessionId);
				} else {
					throw error;
				}
			}
		}
		const kernel = await this.ensureFallbackKernelReady(entry);
		const res = await kernel.execute(code, validTimeoutMs ?? 60_000);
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

	private extractJsonFromRun(run: {
		stdout: string;
		resultRepr?: string;
		error?: string;
		kernelSource: string;
		inspectPayloads?: Array<{ data: string; path?: string }>;
	}): unknown {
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
			{ failIfBusy: params.failIfBusy === true },
		);
		return {
			stdout: run.stdout,
			stderr: run.stderr,
			...(run.resultRepr !== undefined ? { result: run.resultRepr, resultRepr: run.resultRepr } : {}),
			...(run.images && run.images.length > 0
				? {
						images: run.images.map(({ mimeType, dataBase64, path }) => ({
							mimeType,
							dataBase64,
							...(path ? { path } : {}),
						})),
					}
				: {}),
			durationMs: run.durationMs,
			...(run.error ? { error: run.error } : {}),
			kernelSource: run.kernelSource,
		};
	}

	private async handleKernelStatus(params: Record<string, unknown>): Promise<unknown> {
		const entry = await this.resolveEntryForInspect(params);
		const activePythonToolCount = entry.activePythonToolCalls?.size ?? 0;
		const activeToolCount = entry.activeToolCalls?.size ?? 0;
		const localBusy = Boolean(entry.pythonBusy || activePythonToolCount > 0);
		const localActiveExecution = localBusy
			? {
					startedAt: entry.activePythonStartedAt ?? Date.now(),
					elapsedMs:
						entry.activePythonStartedAt !== undefined ? Math.max(0, Date.now() - entry.activePythonStartedAt) : 0,
					codePreview: entry.activePythonCodePreview ?? "",
					internal: false,
				}
			: undefined;

		if (entry.daemonPythonSupported === false) {
			const fallbackIsolated: Record<string, unknown> = {
				state: localBusy ? "executing" : entry.kernel?.isRunning ? "idle" : "not_started",
				busy: localBusy,
				queuedCount: 0,
				backgroundBashCount: 0,
				completedExecutions: 0,
				...(localActiveExecution ? { activeExecution: localActiveExecution } : {}),
				kernelSource: "fallback-isolated",
				agentBusy: Boolean(entry.agentBusy),
				pythonBusy: Boolean(entry.pythonBusy),
				activePythonToolCount,
				activeToolCount,
				...(entry.activeSessionId ? { activeSessionId: entry.activeSessionId } : {}),
			};
			entry.lastKernelStatus = fallbackIsolated;
			return fallbackIsolated;
		}

		const localFallback: Record<string, unknown> = {
			state: localBusy ? "executing" : "idle",
			busy: localBusy,
			queuedCount: 0,
			backgroundBashCount: 0,
			completedExecutions: 0,
			...(localActiveExecution ? { activeExecution: localActiveExecution } : {}),
			kernelSource: "daemon",
			agentBusy: Boolean(entry.agentBusy),
			pythonBusy: Boolean(entry.pythonBusy),
			activePythonToolCount,
			activeToolCount,
			...(entry.activeSessionId ? { activeSessionId: entry.activeSessionId } : {}),
		};

		if (!entry.activeSessionId) {
			const status = { ...localFallback, daemonStatusSupported: false };
			entry.lastKernelStatus = status;
			return status;
		}

		try {
			const client = await this.ensureClient();
			const response = await client.request(
				{ type: "get_kernel_status", activeSessionId: entry.activeSessionId },
				5_000,
			);
			if (response.success && isRecord(response.data)) {
				const merged: Record<string, unknown> = {
					...response.data,
					kernelSource: "daemon",
					daemonStatusSupported: true,
					agentBusy: Boolean(entry.agentBusy),
					pythonBusy: Boolean(entry.pythonBusy),
					activePythonToolCount,
					activeToolCount,
					activeSessionId: entry.activeSessionId,
				};
				entry.lastKernelStatus = merged;
				return merged;
			}
			const errMsg = typeof response.error === "string" ? response.error : "";
			const isUnsupported = this.isUnknownCommandFailure(response) || /not\s+support|unsupported/i.test(errMsg);
			const degraded: Record<string, unknown> = {
				...localFallback,
				daemonStatusSupported: false,
				...(!isUnsupported && errMsg ? { lastError: errMsg } : {}),
			};
			entry.lastKernelStatus = degraded;
			return degraded;
		} catch (error) {
			const msg = error instanceof Error ? error.message : String(error);
			const isUnsupported =
				(isRecord(error) && typeof error.name === "string" && /CapabilityUnavailable/.test(error.name)) ||
				DaemonBridge.isUnsupportedDaemonCommandMessage(msg) ||
				/not\s+support|unsupported/i.test(msg);
			const degraded: Record<string, unknown> = {
				...localFallback,
				daemonStatusSupported: false,
				...(!isUnsupported && msg ? { lastError: msg } : {}),
			};
			entry.lastKernelStatus = degraded;
			return degraded;
		}
	}

	private dedupeInFlight<T>(map: Map<string, Promise<T>>, key: string, run: () => Promise<T>): Promise<T> {
		const inFlight = map.get(key);
		if (inFlight) return inFlight;
		const work = run().finally(() => {
			if (map.get(key) === work) map.delete(key);
		});
		map.set(key, work);
		return work;
	}

	private async inspectList(params: Record<string, unknown>): Promise<unknown> {
		const entry = await this.resolveEntryForInspect(params);
		return this.dedupeInFlight(this.inspectListInFlight, entry.activeSessionId ?? entry.key, () =>
			this.doInspectList(entry),
		);
	}

	private async doInspectList(entry: SessionEntry): Promise<unknown> {
		// Never catch timeout / kernel_busy / transport errors here into paged fallback!
		const run = await this.runCode(entry, buildInspectListCode(), 30_000, true, { failIfBusy: true });
		const kernelSource = run.kernelSource;
		if (run.error) return { variables: [], error: run.error, kernelSource };

		let raw: unknown;
		try {
			raw = this.extractJsonFromRun(run);
		} catch (extractErr) {
			// Only fall back to paged stdout slices when runCode actually completed and the
			// payload was truncated (e.g. non-emit runtime hit the 64 KiB stdout cap).
			if (!this.isInspectOutputTruncationError(extractErr, run)) {
				if (extractErr instanceof BridgeError) throw extractErr;
				throw new BridgeError(
					"python_error",
					extractErr instanceof Error ? extractErr.message : String(extractErr),
				);
			}
			const paged = await this.inspectListPagedViaStdout(entry).catch(() => undefined);
			if (paged) {
				raw = paged;
			} else if (extractErr instanceof BridgeError) {
				throw extractErr;
			} else {
				throw new BridgeError(
					"python_error",
					extractErr instanceof Error ? extractErr.message : String(extractErr),
				);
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
		const maxPages = 16;
		const perPageTimeoutMs = 10_000;
		const totalBudgetMs = 20_000;
		const deadline = Date.now() + totalBudgetMs;
		const out: unknown[] = [];
		for (let page = 0; page < maxPages; page++) {
			const remainingMs = deadline - Date.now();
			if (remainingMs <= 250) return undefined;
			const code = buildInspectPagedListCode(page * pageSize, (page + 1) * pageSize);
			let r: RawCodeRun;
			try {
				r = await this.runCode(entry, code, Math.min(perPageTimeoutMs, remainingMs), true, { failIfBusy: true });
			} catch {
				return undefined;
			}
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
		const run = await this.runCode(entry, buildInspectDetailCode(expr), 30_000, true, { failIfBusy: true });
		if (run.error) return { error: run.error, kernelSource: run.kernelSource };
		const raw = this.extractJsonFromRun(run);
		return isRecord(raw)
			? { ...raw, kernelSource: run.kernelSource }
			: { value: raw, kernelSource: run.kernelSource };
	}

	private async inspectAssign(params: Record<string, unknown>): Promise<unknown> {
		const p = params as InspectAssignParams;
		const entry = await this.resolveEntryForInspect(params);
		const name = p.name ? requireString(p.name, "name") : undefined;
		if (!name && !p.code)
			throw new BridgeError("invalid_params", "inspect.assign requires name (with value) or code");
		if (name && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) {
			throw new BridgeError("invalid_params", "name must be a valid Python identifier");
		}
		const code = p.code
			? p.code
			: `${name} = __import__("json").loads(${JSON.stringify(JSON.stringify(p.value ?? null))})`;
		const run = await this.runCode(entry, code, 30_000, true, { failIfBusy: true });
		return { ok: !run.error, ...(run.error ? { error: run.error } : {}), name, kernelSource: run.kernelSource };
	}

	private async inspectDelete(params: Record<string, unknown>): Promise<unknown> {
		const p = params as InspectDeleteParams;
		const entry = await this.resolveEntryForInspect(params);
		const name = requireString(p.name, "name");
		if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) {
			throw new BridgeError("invalid_params", "name must be a valid Python identifier");
		}
		const run = await this.runCode(entry, `globals().pop(${JSON.stringify(name)}, None)`, 15_000, true, {
			failIfBusy: true,
		});
		return { ok: !run.error, ...(run.error ? { error: run.error } : {}), name, kernelSource: run.kernelSource };
	}

	private async resolveTargetActiveSessionId(params: Record<string, unknown>): Promise<string> {
		await this.ensureDaemon(this.primaryCwd);
		const client = await this.ensureClient();
		const sessionPath =
			typeof params.sessionPath === "string" && params.sessionPath.trim() ? params.sessionPath.trim() : undefined;
		const sidParam =
			(typeof params.activeSessionId === "string" && params.activeSessionId.trim()
				? params.activeSessionId.trim()
				: undefined) ??
			(typeof params.sessionId === "string" && params.sessionId.trim() ? params.sessionId.trim() : undefined) ??
			(typeof params.rlmChildId === "string" && params.rlmChildId.trim() ? params.rlmChildId.trim() : undefined) ??
			(typeof params.agentId === "string" && params.agentId.trim() ? params.agentId.trim() : undefined);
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
				await client.request(
					{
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
					},
					60_000,
				),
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
					(entry.sessionFile &&
						(entry.sessionFile === sidParam ||
							(looksLikePath(sidParam) && canonicalPath(entry.sessionFile) === canonicalPath(sidParam))))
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
		const dataBase64 =
			typeof raw.dataBase64 === "string"
				? raw.dataBase64
				: typeof raw.data === "string"
					? raw.data
					: typeof raw.base64 === "string"
						? raw.base64
						: undefined;
		const mimeType =
			typeof raw.mimeType === "string"
				? raw.mimeType
				: typeof raw.mediaType === "string"
					? raw.mediaType
					: "image/png";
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
					else if (block.type === "thinking" && typeof block.thinking === "string")
						thinkingParts.push(block.thinking);
					else if (block.type === "image" || block.type === "image_url") {
						const img = this.normalizeImageAttachment(
							block.type === "image_url" && isRecord(block.image_url)
								? {
										...block.image_url,
										data:
											typeof block.image_url.url === "string"
												? block.image_url.url.split(",")[1]
												: undefined,
										mimeType: "image/png",
									}
								: block,
						);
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
		const sentAgentMessages =
			details && Array.isArray(details.sentAgentMessages)
				? details.sentAgentMessages
				: Array.isArray(raw.sentAgentMessages)
					? raw.sentAgentMessages
					: undefined;

		const role = typeof raw.role === "string" ? raw.role : "unknown";
		const isAgentMsg =
			raw.customType === "agent_message" ||
			(role === "custom" &&
				isRecord(raw.details) &&
				typeof raw.details.message === "string" &&
				isRecord(raw.details.from));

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
			rawMessages = Array.isArray(got) ? got : isRecord(got) && Array.isArray(got.messages) ? got.messages : [];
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
		} catch {
			/* fall back to connection stats below */
		}

		let state: AgentConnectionState | undefined;
		const entry = this.findAttachedEntryByActiveId(activeSessionId);
		try {
			if (entry) {
				state = await entry.connection.getState();
			} else {
				const rawState = unwrapDaemonData(
					await client.request({ type: "get_connection_state", activeSessionId }, 30_000),
				);
				if (isRecord(rawState)) state = rawState as unknown as AgentConnectionState;
			}
		} catch {
			// State may be unavailable during compaction/replacement; use stats only.
		}

		if (Object.keys(stats).length === 0 && entry?.connection.getSessionStats) {
			try {
				const sData = await entry.connection.getSessionStats();
				if (isRecord(sData)) stats = sData;
			} catch {
				/* keep empty stats */
			}
		}

		// Context occupancy is window-scoped and distinct from cumulative session billing tokens.
		// Live get_session_stats is authoritative over cached getState() snapshots so stale cached
		// percentages cannot override fresh stats or resurrect pre-compaction numbers over null.
		const stateCu = isRecord(state?.contextUsage) ? state.contextUsage : undefined;
		const statsCu = isRecord(stats.contextUsage) ? stats.contextUsage : undefined;
		const pickNumber = (...vals: unknown[]): number | null => {
			for (const v of vals) if (typeof v === "number" && Number.isFinite(v)) return v;
			return null;
		};
		const primaryCu = statsCu ?? (stats.contextUsage === null ? undefined : stateCu);
		const contextTokens = pickNumber(primaryCu?.tokens);
		const contextWindow = pickNumber(primaryCu?.contextWindow, statsCu?.contextWindow, stateCu?.contextWindow);
		let contextPercent = pickNumber(primaryCu?.percent);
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
			total: pickNumber(rawTokens.total) ?? inputTokens + outputTokens + cacheReadTokens + cacheWriteTokens,
		};
		const cost = pickNumber(stats.cost) ?? 0;

		const modelObj = state?.model ?? stats.model;
		const model = isRecord(modelObj)
			? typeof modelObj.id === "string"
				? typeof modelObj.provider === "string"
					? `${modelObj.provider}/${modelObj.id}`
					: modelObj.id
				: String(modelObj.id ?? "")
			: typeof modelObj === "string"
				? modelObj
				: null;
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
			...(() => {
				const avail =
					state?.availableThinkingLevels ??
					(Array.isArray(stats.availableThinkingLevels) ? stats.availableThinkingLevels : undefined) ??
					computeSupportedThinkingLevelsSafe(modelObj);
				return avail && avail.length > 0 ? { availableThinkingLevels: avail } : {};
			})(),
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
		} catch {
			/* tolerate */
		}

		let state: AgentConnectionState | undefined;
		try {
			const entry = this.findAttachedEntryByActiveId(activeSessionId);
			if (entry) {
				state = await entry.connection.getState();
			} else {
				const rawState = unwrapDaemonData(
					await client.request({ type: "get_connection_state", activeSessionId }, 30_000),
				);
				if (isRecord(rawState)) state = rawState as unknown as AgentConnectionState;
			}
		} catch {
			/* tolerate */
		}

		const selfSummary =
			activeSummaries.find((s) => s.activeSessionId === activeSessionId) ??
			activeSummaries.find((s) => s.sessionId === state?.sessionId);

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
			...(() => {
				const avail =
					state?.availableThinkingLevels ??
					selfSummary?.availableThinkingLevels ??
					computeSupportedThinkingLevelsSafe(state?.model ?? selfSummary?.model);
				return avail && avail.length > 0 ? { availableThinkingLevels: avail } : {};
			})(),
			model: state?.model ? `${state.model.provider}/${state.model.id}` : (selfSummary?.model ?? null),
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
				} catch {
					/* tolerate */
				}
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
			const isChild =
				(s.parentActiveSessionId && s.parentActiveSessionId === activeSessionId) ||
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
		} catch {
			/* fall back to active summaries / roster */
		}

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
			const ps = activeSummaries.find(
				(s) =>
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
				parent = {
					id: parentSession ?? parentActive,
					sessionId: parentSession ?? null,
					activeSessionId: parentActive ?? null,
					name: null,
					status: "inactive",
				};
			}
		}

		return { self, children, peers, parent, peersSource: peersRawSource };
	}

	private async inspectDetail(params: Record<string, unknown>): Promise<unknown> {
		const name = requireString(params.name ?? params.expr, "name");
		const entry = await this.resolveEntryForInspect(params);
		return this.dedupeInFlight(this.inspectDetailInFlight, `${entry.activeSessionId ?? entry.key}\0${name}`, () =>
			this.doInspectDetail(entry, name),
		);
	}

	private async doInspectDetail(entry: SessionEntry, name: string): Promise<unknown> {
		const run = await this.runCode(entry, buildInspectVarDetailCode(name), 30_000, true, { failIfBusy: true });
		if (run.error) {
			return { name, error: run.error, kernelSource: run.kernelSource };
		}
		const raw = this.extractJsonFromRun(run);
		if (!isRecord(raw)) {
			return {
				name,
				repr: String(raw),
				isImage: false,
				isDataFrame: false,
				sizeLabel: "",
				kernelSource: run.kernelSource,
			};
		}
		if (raw.error) {
			return {
				name,
				error: raw.error,
				isImage: false,
				isDataFrame: false,
				sizeLabel: "",
				kernelSource: run.kernelSource,
			};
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
		this.clearAllCoalescedUpdates();
		this.inspectListInFlight.clear();
		this.inspectDetailInFlight.clear();
		this.attachInFlight.clear();
		this.watchInFlight.clear();
		this.sessionDedup.clear();
		this.lastActiveSummaries = [];
		for (const [k, w] of [...this.watchers.entries()]) {
			this.watchers.delete(k);
			try {
				w.unsubscribe();
			} catch {
				/* ignore */
			}
			if (w.close) await w.close().catch(() => undefined);
		}
		const uniqueEntries = new Set(this.sessions.values());
		for (const entry of uniqueEntries) {
			entry.active = false;
			entry.subscriptionId = 0;
			try {
				entry.unsubscribe();
			} catch {
				/* ignore */
			}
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
			try {
				c.close();
			} catch {
				/* ignore */
			}
		}
	}
}
