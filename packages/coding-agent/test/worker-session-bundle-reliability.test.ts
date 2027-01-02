import { createHash, randomUUID } from "node:crypto";
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	realpathSync,
	rmSync,
	utimesSync,
	writeFileSync,
} from "node:fs";
import type { Socket } from "node:net";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { PassThrough } from "node:stream";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
	createTarGzArchive,
	exportSessionBundle,
	extractTarGzArchive,
	importSessionBundle,
	SESSION_BUNDLE_EXTENSION,
	type SessionBundleManifest,
} from "../src/core/session-bundle.js";
import {
	acquireSessionLease,
	canonicalSessionPath,
	SESSION_LEASE_OWNER_ID_ENV,
	SESSION_LEASES_ENABLED_ENV,
	SessionAlreadyActiveError,
} from "../src/core/session-lease.js";
import {
	CURRENT_SESSION_VERSION,
	getSessionArtifactPath,
	parseSessionEntries,
	SessionManager,
} from "../src/core/session-manager.js";
import {
	DaemonAgentConnection,
	isUnsupportedSessionBundleCommand,
} from "../src/modes/agent-connection/daemon-agent-connection.js";
import type { ActiveSessionState, DaemonSocketClient } from "../src/modes/daemon/active-session-state.js";
import {
	DaemonCapabilityUnavailableError,
	DaemonClient,
	type DaemonTransportClient,
} from "../src/modes/daemon/daemon-client.js";
import {
	AgentDaemon,
	markClientSnapshotStreaming,
	setDaemonClientSessionCapabilities,
} from "../src/modes/daemon/daemon-mode.js";
import {
	DAEMON_PROTOCOL_INFO,
	type DaemonAttachResult,
	type DaemonCommand,
	type DaemonOutbound,
	type DaemonResponse,
} from "../src/modes/daemon/daemon-protocol.js";
import type { SessionSummary } from "../src/modes/daemon/daemon-session-list.js";
import { isDaemonWorkerFrameHeader } from "../src/modes/daemon/daemon-worker-protocol.js";
import { RlmSpawnLedger } from "../src/modes/daemon/rlm-ledger.js";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.js";
import { PrivateFrameDecoder } from "../src/modes/session-worker/private-framing.js";

const tempDirs: string[] = [];

afterEach(() => {
	vi.restoreAllMocks();
	while (tempDirs.length > 0) {
		const dir = tempDirs.pop()!;
		rmSync(dir, { recursive: true, force: true });
	}
});

function createTempDir(prefix = "prime-b2h-"): string {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), prefix)));
	tempDirs.push(dir);
	return dir;
}

function createDeferred<T = void>(): {
	promise: Promise<T>;
	resolve: (value: T | PromiseLike<T>) => void;
	reject: (error?: unknown) => void;
} {
	let resolveFn!: (value: T | PromiseLike<T>) => void;
	let rejectFn!: (error?: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolveFn = res;
		rejectFn = rej;
	});
	return { promise, resolve: resolveFn, reject: rejectFn };
}

function userMsg(text: string, ts = 1_780_000_000_000) {
	return { role: "user" as const, content: text, timestamp: ts };
}

function assistantMsg(text: string, ts = 1_780_000_001_000) {
	return {
		role: "assistant" as const,
		content: [{ type: "text" as const, text }],
		api: "anthropic-messages" as const,
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		usage: {
			input: 10,
			output: 5,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 15,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason: "stop" as const,
		timestamp: ts,
	};
}

function makeSocketClient(
	id: string,
	activeSessionId: string,
	extra: Partial<DaemonSocketClient> = {},
): DaemonSocketClient {
	return {
		id,
		socket: { destroyed: false, write: vi.fn(() => true), end: vi.fn(), destroy: vi.fn() } as unknown as Socket,
		attachedActiveSessionIds: new Set([activeSessionId]),
		catchupActiveSessionIds: new Set(),
		detachInput: vi.fn(),
		supportsExtensionUi: false,
		capabilities: new Set(),
		...extra,
	} as DaemonSocketClient;
}

function makeSummary(activeSessionId: string, sessionId = "sess-1"): SessionSummary {
	return {
		id: activeSessionId,
		activeSessionId,
		lifecycle: "live",
		activity: "idle",
		isSessionActive: false,
		sessionId,
		cwd: "/tmp",
		isStreaming: false,
		isCompacting: false,
		attachedClients: 0,
		messageCount: 1,
		sessionActions: { queuedCount: 0, steering: [], followUps: [] },
	};
}

function makeDaemonSocketPath(root: string, label: string): string {
	return process.platform === "win32"
		? `\\\\.\\pipe\\prime-b2h-${label}-${randomUUID().slice(0, 10)}`
		: join(root, `${label}.sock`);
}

async function stopDaemon(daemon: AgentDaemon): Promise<void> {
	const internals = daemon as unknown as {
		server?: { close: (cb: () => void) => void };
		cronScheduler?: { stop: () => void };
		summarizer?: { stop: () => void };
		signalCleanupHandlers?: Array<() => void>;
		cleanupSocketPath?: () => void;
	};
	internals.summarizer?.stop();
	for (const cleanup of internals.signalCleanupHandlers ?? []) cleanup();
	internals.cronScheduler?.stop();
	await new Promise<void>((resolveClose) => {
		if (!internals.server) resolveClose();
		else internals.server.close(() => resolveClose());
	});
	internals.cleanupSocketPath?.();
}

describe("Batch 2H: SessionManager parent relinking (#1)", () => {
	it("preserves full pre-label history and tree connectivity when createBranchedSession strips intermediate labels", () => {
		const root = createTempDir("prime-b2h-branch-label-");
		const sessionDir = join(root, "sessions");
		mkdirSync(sessionDir, { recursive: true });

		const manager = SessionManager.create(root, sessionDir);
		const m1 = manager.appendMessage(userMsg("turn 1 user"));
		const m2 = manager.appendMessage(assistantMsg("turn 1 assistant"));
		// Insert two consecutive intermediate label entries on the active branch.
		manager.appendLabelChange(m1, "checkpoint-a");
		manager.appendLabelChange(m2, "checkpoint-b");
		const m3 = manager.appendMessage(userMsg("turn 2 user"));
		const m4 = manager.appendMessage(assistantMsg("turn 2 assistant"));

		const branchedFile = manager.createBranchedSession(m4);
		expect(branchedFile).toBeDefined();
		expect(existsSync(branchedFile!)).toBe(true);

		// In-memory state immediately after branching must preserve all 4 messages and both labels.
		const ctx = manager.buildSessionContext();
		expect(ctx.messages.map((m) => m.role)).toEqual(["user", "assistant", "user", "assistant"]);
		expect(manager.getLabel(m1)).toBe("checkpoint-a");
		expect(manager.getLabel(m2)).toBe("checkpoint-b");
		expect(manager.getTree()).toHaveLength(1);

		// Persisted JSONL reopened from disk must have zero dangling parentId links and all 4 messages.
		const reopened = SessionManager.open(branchedFile!, sessionDir);
		const reopenedCtx = reopened.buildSessionContext();
		expect(reopenedCtx.messages.map((m) => m.role)).toEqual(["user", "assistant", "user", "assistant"]);
		expect(reopened.getBranch().filter((e) => e.type === "message")).toHaveLength(4);
		expect(reopened.getTree()).toHaveLength(1);
		expect(reopened.getLabel(m1)).toBe("checkpoint-a");
		expect(reopened.getLabel(m2)).toBe("checkpoint-b");

		const persistedEntries = reopened.getEntries();
		const ids = new Set(persistedEntries.map((e) => e.id));
		for (const entry of persistedEntries) {
			if (entry.parentId !== null) {
				expect(ids.has(entry.parentId)).toBe(true);
			}
		}
		const persistedM3 = persistedEntries.find((e) => e.id === m3);
		expect(persistedM3?.parentId).toBe(m2);
	});

	it("preserves full pre-label history in inMemory createBranchedSession and git_state relinking in forkFrom", () => {
		const mem = SessionManager.inMemory("/tmp/project");
		const m1 = mem.appendMessage(userMsg("hello"));
		const m2 = mem.appendMessage(assistantMsg("world"));
		mem.appendLabelChange(m1, "start");
		const m3 = mem.appendMessage(userMsg("follow up"));

		expect(mem.createBranchedSession(m3)).toBeUndefined();
		expect(mem.buildSessionContext().messages.map((m) => m.role)).toEqual(["user", "assistant", "user"]);
		expect(mem.getTree()).toHaveLength(1);
		expect(mem.getLabel(m1)).toBe("start");
		expect(mem.getEntry(m3)?.parentId).toBe(m2);

		// Verify forkFrom continues to relink around stripped git_state entries cleanly.
		const root = createTempDir("prime-b2h-forkfrom-");
		const sessionDir = join(root, "sessions");
		mkdirSync(sessionDir, { recursive: true });
		const srcFile = join(sessionDir, `${randomUUID()}.jsonl`);
		writeFileSync(
			srcFile,
			`${[
				JSON.stringify({
					type: "session",
					version: CURRENT_SESSION_VERSION,
					id: "src-1",
					timestamp: "2026-06-01T10:00:00.000Z",
					cwd: root,
				}),
				JSON.stringify({
					type: "git_state",
					id: "g1",
					parentId: null,
					timestamp: "2026-06-01T10:00:01.000Z",
					git: { branch: "main" },
				}),
				JSON.stringify({
					type: "message",
					id: "u1",
					parentId: "g1",
					timestamp: "2026-06-01T10:00:02.000Z",
					message: userMsg("first"),
				}),
				JSON.stringify({
					type: "git_state",
					id: "g2",
					parentId: "u1",
					timestamp: "2026-06-01T10:00:03.000Z",
					git: { branch: "feat" },
				}),
				JSON.stringify({
					type: "message",
					id: "a1",
					parentId: "g2",
					timestamp: "2026-06-01T10:00:04.000Z",
					message: assistantMsg("reply"),
				}),
			].join("\n")}\n`,
			"utf8",
		);
		const forked = SessionManager.forkFrom(srcFile, root, sessionDir);
		expect(forked.getEntries().some((e) => e.type === "git_state")).toBe(false);
		expect(forked.getEntry("u1")?.parentId).toBeNull();
		expect(forked.getEntry("a1")?.parentId).toBe("u1");
		expect(forked.buildSessionContext().messages).toHaveLength(2);
	});
});

describe("Batch 2H: Worker passivation, flush, deferred frames, shutdown, and continueRecent lease (#2-#7)", () => {
	it("Bug #2: passivates an idle subagent when only the supervisor socket remains subscribed without extension_ui", async () => {
		const root = createTempDir("prime-b2h-passivate-sup-");
		const sessionsDir = join(root, "sessions");
		mkdirSync(sessionsDir, { recursive: true });

		const parentMgr = SessionManager.create(root, sessionsDir);
		parentMgr.newSession();
		parentMgr.appendMessage(userMsg("root", Date.parse("2026-01-01T00:00:00.000Z")));
		parentMgr.appendMessage(assistantMsg("ok", Date.parse("2026-01-01T00:00:01.000Z")));
		parentMgr.flushNow();

		const childDir = join(parentMgr.getSessionArtifactDir()!, "sub-idle0001");
		mkdirSync(childDir, { recursive: true });
		const childMgr = SessionManager.create(root, childDir);
		childMgr.newSession({ parentSession: parentMgr.getSessionFile(), rlmDepth: 1 });
		childMgr.appendMessage(userMsg("sub task", Date.parse("2026-01-01T00:00:00.000Z")));
		childMgr.appendMessage(assistantMsg("sub done", Date.parse("2026-01-01T00:00:01.000Z")));
		childMgr.flushNow();

		const daemon = new AgentDaemon(makeDaemonSocketPath(root, "passivate"), {
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: sessionsDir },
			createRuntime: vi.fn() as never,
			worker: { authenticationToken: "tok" },
		});
		const internals = daemon as unknown as {
			sessions: Map<string, ActiveSessionState>;
			listPassiveRlmSubagents: ReturnType<typeof vi.fn>;
			passivateIdleChildren(threshold: number, now: number, limit: number): Promise<number>;
		};
		internals.listPassiveRlmSubagents = vi.fn(async () => []);

		const parentState: ActiveSessionState = {
			activeSessionId: "active-root",
			eventGeneration: "gen-root",
			lastEventSequence: 0,
			clients: new Set(),
			pendingAttaches: 0,
			extensionUiRequests: new Map(),
			runtime: {
				metadata: { kind: "top-level", createdAt: 1 },
				diagnostics: [],
				dispose: vi.fn(async () => {}),
				session: {
					sessionId: parentMgr.getSessionId(),
					sessionFile: parentMgr.getSessionFile(),
					sessionName: "root",
					messages: parentMgr.buildSessionContext().messages,
					sessionManager: parentMgr,
					isStreaming: false,
					isCompacting: false,
					isBashRunning: false,
					isSessionActive: false,
					hasRunningRlmChildren: () => false,
					hasPendingAdmissionWaiters: false,
					unfinishedActionCount: 0,
					getSessionActionSnapshot: () => ({ queuedCount: 0, steering: [], followUps: [] }),
					state: { pendingToolCalls: new Set() },
					releaseRlmChildSession: vi.fn(() => vi.fn()),
					abort: vi.fn(async () => {}),
				},
			},
		} as unknown as ActiveSessionState;

		const childState: ActiveSessionState = {
			activeSessionId: "active-child",
			eventGeneration: "gen-child",
			lastEventSequence: 0,
			clients: new Set(),
			pendingAttaches: 0,
			extensionUiRequests: new Map(),
			runtime: {
				metadata: {
					kind: "subagent",
					parentActiveSessionId: "active-root",
					parentSessionId: parentMgr.getSessionId(),
					rlmChildId: "sub-idle0001",
					createdAt: 1,
				},
				diagnostics: [],
				dispose: vi.fn(async () => {}),
				session: {
					sessionId: childMgr.getSessionId(),
					sessionFile: childMgr.getSessionFile(),
					sessionName: "idle-child",
					messages: childMgr.buildSessionContext().messages,
					sessionManager: childMgr,
					isStreaming: false,
					isCompacting: false,
					isBashRunning: false,
					isSessionActive: false,
					hasRunningRlmChildren: () => false,
					hasPendingAdmissionWaiters: false,
					unfinishedActionCount: 0,
					getSessionActionSnapshot: () => ({ queuedCount: 0, steering: [], followUps: [] }),
					state: { pendingToolCalls: new Set() },
					abort: vi.fn(async () => {}),
				},
			},
		} as unknown as ActiveSessionState;

		internals.sessions.set(parentState.activeSessionId, parentState);
		internals.sessions.set(childState.activeSessionId, childState);

		const supervisor = makeSocketClient("sup-1", parentState.activeSessionId, {
			authenticationRole: "supervisor",
			transport: "private-framed",
		});
		// Supervisor holds extension_ui on BOTH root and child while a viewer inspects the child.
		setDaemonClientSessionCapabilities(supervisor, parentState.activeSessionId, new Set(["extension_ui"]));
		setDaemonClientSessionCapabilities(supervisor, childState.activeSessionId, new Set(["extension_ui"]));
		parentState.clients.add(supervisor);
		childState.clients.add(supervisor);
		supervisor.attachedActiveSessionIds.add(childState.activeSessionId);

		const now = Date.parse("2036-08-01T12:00:00.000Z");
		// While supervisor actively advertises extension_ui for the child, child stays resident.
		expect(await internals.passivateIdleChildren(90, now, 1)).toBe(0);
		expect(internals.sessions.has(childState.activeSessionId)).toBe(true);

		// A direct session_client peer also keeps the child resident even after supervisor drops extension_ui.
		const peer = makeSocketClient("peer-1", childState.activeSessionId, {
			authenticationRole: "session_client",
		});
		childState.clients.add(peer);
		setDaemonClientSessionCapabilities(supervisor, childState.activeSessionId, new Set(["chunked_snapshot"]));
		expect(await internals.passivateIdleChildren(90, now, 1)).toBe(0);

		// Once direct peer detaches and only supervisor remains (even though supervisor still has extension_ui on parent!),
		// the idle child passivates cleanly.
		childState.clients.delete(peer);
		expect(await internals.passivateIdleChildren(90, now, 1)).toBe(1);
		expect(internals.sessions.has(childState.activeSessionId)).toBe(false);
	});

	it("Bug #3: flushes prime-agent.update_restart marker and pre-assistant entries on update/shutdown close without materializing empty drafts", async () => {
		const root = createTempDir("prime-b2h-flush-close-");
		const sessionsDir = join(root, "sessions");
		mkdirSync(sessionsDir, { recursive: true });

		const daemon = new AgentDaemon(makeDaemonSocketPath(root, "flush"), {
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: sessionsDir },
			createRuntime: vi.fn() as never,
		});
		const internals = daemon as unknown as {
			sessions: Map<string, ActiveSessionState>;
			appendUpdateRestartMarker(
				state: ActiveSessionState,
				restartSession: {
					activeSessionId: string;
					shouldResume: boolean;
					wasStreaming: boolean;
					wasCompacting: boolean;
					wasBashRunning: boolean;
					hadRunningRlmChildren: boolean;
					wasRetrying: boolean;
					hadAcceptedPromptInFlight: boolean;
				},
			): void;
			closeSession(state: ActiveSessionState, reason: "update" | "shutdown"): Promise<void>;
		};

		const makeRuntimeState = (activeSessionId: string, mgr: SessionManager): ActiveSessionState =>
			({
				activeSessionId,
				eventGeneration: `gen-${activeSessionId}`,
				lastEventSequence: 0,
				clients: new Set(),
				pendingAttaches: 0,
				extensionUiRequests: new Map(),
				runtime: {
					metadata: { kind: "top-level", createdAt: 1 },
					dispose: vi.fn(async () => {}),
					session: {
						sessionId: mgr.getSessionId(),
						sessionFile: mgr.getSessionFile(),
						messages: mgr.buildSessionContext().messages,
						sessionManager: mgr,
						isBashRunning: false,
						abortForUpdateRestart: vi.fn(),
						abort: vi.fn(async () => {}),
					},
				},
			}) as unknown as ActiveSessionState;

		// 1. Pre-assistant session closed for update restart: marker must be flushed to disk.
		const updateMgr = SessionManager.create(root, sessionsDir);
		updateMgr.appendMessage(userMsg("first turn in flight"));
		const updateFile = updateMgr.getSessionFile()!;
		expect(existsSync(updateFile)).toBe(false);
		const updateState = makeRuntimeState("active-update", updateMgr);
		internals.sessions.set(updateState.activeSessionId, updateState);
		internals.appendUpdateRestartMarker(updateState, {
			activeSessionId: updateState.activeSessionId,
			shouldResume: true,
			wasStreaming: true,
			wasCompacting: false,
			wasBashRunning: false,
			hadRunningRlmChildren: false,
			wasRetrying: false,
			hadAcceptedPromptInFlight: false,
		});
		await internals.closeSession(updateState, "update");
		expect(existsSync(updateFile)).toBe(true);
		const updateEntries = parseSessionEntries(readFileSync(updateFile, "utf8"));
		expect(updateEntries.some((e) => e.type === "message")).toBe(true);
		expect(
			updateEntries.some((e) => e.type === "custom_message" && e.customType === "prime-agent.update_restart"),
		).toBe(true);

		// 2. Pre-assistant session closed for graceful shutdown: user message must be flushed to disk.
		const shutdownMgr = SessionManager.create(root, sessionsDir);
		shutdownMgr.appendMessage(userMsg("prompt before shutdown"));
		const shutdownFile = shutdownMgr.getSessionFile()!;
		expect(existsSync(shutdownFile)).toBe(false);
		const shutdownState = makeRuntimeState("active-shutdown", shutdownMgr);
		internals.sessions.set(shutdownState.activeSessionId, shutdownState);
		await internals.closeSession(shutdownState, "shutdown");
		expect(existsSync(shutdownFile)).toBe(true);
		const shutdownEntries = parseSessionEntries(readFileSync(shutdownFile, "utf8"));
		expect(shutdownEntries.some((e) => e.type === "message")).toBe(true);

		// 3. Empty draft closed for shutdown: must NOT create an empty JSONL file on disk.
		const draftMgr = SessionManager.create(root, sessionsDir);
		const draftFile = draftMgr.getSessionFile()!;
		expect(existsSync(draftFile)).toBe(false);
		const draftState = makeRuntimeState("active-draft", draftMgr);
		internals.sessions.set(draftState.activeSessionId, draftState);
		await internals.closeSession(draftState, "shutdown");
		expect(existsSync(draftFile)).toBe(false);
	});

	it("Bug #4: clears client.deferredSessionFramesDropped on closeSessionOnce so a rehydrated session receives live events", async () => {
		const root = createTempDir("prime-b2h-dropped-clear-");
		const daemon = new AgentDaemon(makeDaemonSocketPath(root, "dropped"), {
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
			createRuntime: vi.fn() as never,
		});
		const internals = daemon as unknown as {
			sessions: Map<string, ActiveSessionState>;
			closeSession(state: ActiveSessionState, reason: "shutdown"): Promise<void>;
			broadcastToSession(state: ActiveSessionState, message: DaemonOutbound): void;
		};

		const activeSessionId = "reused-subagent-id";
		const written: DaemonOutbound[] = [];
		const socket = {
			destroyed: false,
			writableLength: 0,
			write: vi.fn((chunk: string | Buffer) => {
				written.push(JSON.parse(chunk.toString("utf8")) as DaemonOutbound);
				return true;
			}),
		} as unknown as Socket;
		const client = makeSocketClient("client-long-lived", activeSessionId, {
			socket,
			transport: "jsonl",
			deferredSessionFramesDropped: new Set([activeSessionId]),
		});

		const makeStubState = (gen: string): ActiveSessionState =>
			({
				activeSessionId,
				eventGeneration: gen,
				lastEventSequence: 0,
				clients: new Set([client]),
				pendingAttaches: 0,
				extensionUiRequests: new Map(),
				runtime: {
					metadata: { kind: "top-level", createdAt: 1 },
					dispose: vi.fn(async () => {}),
					session: {
						sessionId: "sess-reused",
						sessionFile: undefined,
						messages: [],
						isBashRunning: false,
						abort: vi.fn(async () => {}),
						sessionManager: { appendSessionState: vi.fn(), hasUserContent: () => false },
					},
				},
			}) as unknown as ActiveSessionState;

		const state1 = makeStubState("gen-1");
		internals.sessions.set(activeSessionId, state1);
		await internals.closeSession(state1, "shutdown");
		expect(client.deferredSessionFramesDropped?.has(activeSessionId)).toBe(false);

		// Rehydrate with the exact same activeSessionId and re-subscribe without chunked snapshot streaming.
		const state2 = makeStubState("gen-2");
		internals.sessions.set(activeSessionId, state2);
		client.attachedActiveSessionIds.add(activeSessionId);
		written.length = 0;

		internals.broadcastToSession(state2, {
			type: "session_event",
			activeSessionId,
			event: { type: "session_info_changed", name: "after-rehydrate" },
		});
		expect(written).toEqual([
			expect.objectContaining({
				type: "session_event",
				activeSessionId,
				event: { type: "session_info_changed", name: "after-rehydrate" },
			}),
		]);
	});

	it("Bug #5: awaits in-flight graceful shutdown on concurrent graceful/first-signal re-entry while keeping double-SIGTERM escape hatch", async () => {
		const makeShutdownHarness = () => {
			const root = createTempDir("prime-b2h-shutdown-");
			const daemon = new AgentDaemon(makeDaemonSocketPath(root, "sd"), {
				defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
				createRuntime: vi.fn() as never,
			});
			const internals = daemon as unknown as {
				shutdown(exitCode: number): Promise<never>;
				closeSession: ReturnType<typeof vi.fn>;
				sessions: Map<string, unknown>;
				server: { close: ReturnType<typeof vi.fn> };
				summarizer: { stop: ReturnType<typeof vi.fn> };
				cronScheduler: { stop: ReturnType<typeof vi.fn> };
				log: ReturnType<typeof vi.fn>;
				ownsSocketPath: boolean;
			};
			internals.summarizer = { stop: vi.fn() };
			internals.cronScheduler = { stop: vi.fn() };
			internals.log = vi.fn();
			internals.ownsSocketPath = true;
			internals.server = { close: vi.fn((cb?: () => void) => cb?.()) };
			return internals;
		};

		// Case A: Graceful shutdown(0) followed by second shutdown(0) and first SIGTERM(143) must NOT exit mid-closeSession.
		{
			const internals = makeShutdownHarness();
			const closeStarted = createDeferred<void>();
			const releaseClose = createDeferred<void>();
			let closeFinished = false;
			internals.sessions.set("s1", { activeSessionId: "s1" });
			internals.closeSession = vi.fn(async () => {
				closeStarted.resolve();
				await releaseClose.promise;
				closeFinished = true;
			});
			const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => {
				throw new Error("MOCK_EXIT");
			}) as never);

			const first = internals.shutdown(0).catch((err) => err);
			await closeStarted.promise;

			const secondGraceful = internals.shutdown(0).catch((err) => err);
			const firstSigterm = internals.shutdown(143).catch((err) => err);
			await Promise.resolve();
			expect(exitSpy).not.toHaveBeenCalled();
			expect(closeFinished).toBe(false);

			releaseClose.resolve();
			const [r1, r2, r3] = await Promise.all([first, secondGraceful, firstSigterm]);
			expect(closeFinished).toBe(true);
			expect(exitSpy).toHaveBeenCalledTimes(1);
			expect(exitSpy).toHaveBeenCalledWith(0);
			expect((r1 as Error).message).toBe("MOCK_EXIT");
			expect((r2 as Error).message).toBe("MOCK_EXIT");
			expect((r3 as Error).message).toBe("MOCK_EXIT");
			exitSpy.mockRestore();
		}

		// Case B: Signal shutdown(143) followed by SIGHUP(129) and graceful shutdown(0) awaits teardown;
		// a second SIGTERM(143) still triggers immediate socket cleanup + process.exit(143).
		{
			const internals = makeShutdownHarness();
			const closeStarted = createDeferred<void>();
			const releaseClose = createDeferred<void>();
			internals.sessions.set("s1", { activeSessionId: "s1" });
			internals.closeSession = vi.fn(async () => {
				closeStarted.resolve();
				await releaseClose.promise;
			});
			const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => {
				throw new Error("MOCK_EXIT");
			}) as never);

			const first = internals.shutdown(143).catch((err) => err);
			await closeStarted.promise;

			const sighup = internals.shutdown(129).catch((err) => err);
			const graceful = internals.shutdown(0).catch((err) => err);
			await Promise.resolve();
			expect(exitSpy).not.toHaveBeenCalled();

			// Second SIGTERM force-exits immediately.
			await expect(internals.shutdown(143)).rejects.toThrow("MOCK_EXIT");
			expect(exitSpy).toHaveBeenCalledWith(143);

			releaseClose.resolve();
			await Promise.all([first, sighup, graceful]);
		}
	});

	it("Bug #6: drops pre-snapshot and stale-generation deferred frames after snapshot completion, replaying only post-snapshot frames", async () => {
		const root = createTempDir("prime-b2h-presnap-");
		const daemon = new AgentDaemon(makeDaemonSocketPath(root, "presnap"), {
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
			createRuntime: vi.fn() as never,
		});
		const activeSessionId = "active-stream";
		const socket = new PassThrough();
		const writtenChunks: Buffer[] = [];
		socket.on("data", (chunk: Buffer) => writtenChunks.push(chunk));

		const client = makeSocketClient("sup", activeSessionId, {
			socket: socket as unknown as Socket,
			transport: "private-framed",
			authenticationRole: "supervisor",
			capabilities: new Set(["chunked_snapshot"]),
		});
		const state = {
			activeSessionId,
			clients: new Set([client]),
			eventGeneration: "gen-live",
			lastEventSequence: 0,
			runtime: { metadata: { kind: "top-level", createdAt: 1 } },
		} as unknown as ActiveSessionState;

		const internals = daemon as unknown as {
			sessions: Map<string, ActiveSessionState>;
			broadcastToSession(state: ActiveSessionState, message: DaemonOutbound): void;
			streamWorkerSnapshot(
				client: DaemonSocketClient,
				result: DaemonAttachResult,
				transcript: AsyncIterable<Buffer>,
				purpose: "attach",
				signal: AbortSignal,
				marked: boolean,
			): Promise<void>;
		};
		internals.sessions.set(activeSessionId, state);

		const makeSequencedEvent = (seq: number, generation: string, name: string): DaemonOutbound => ({
			type: "session_event",
			activeSessionId,
			event: { type: "session_info_changed", name },
			meta: {
				id: `${activeSessionId}:${seq}`,
				protocol: DAEMON_PROTOCOL_INFO,
				activeSessionId,
				sequence: seq,
				cursor: { generation, sequence: seq },
				emittedAt: "2026-01-01T00:00:00.000Z",
			},
		});

		const signal = markClientSnapshotStreaming(client, activeSessionId);
		// Pre-snapshot events buffered while createSessionSnapshot awaited async child discovery.
		internals.broadcastToSession(state, makeSequencedEvent(1, "gen-live", "pre-snap-1"));
		internals.broadcastToSession(state, makeSequencedEvent(2, "gen-live", "pre-snap-2"));
		// Stale-generation event from a previous incarnation.
		internals.broadcastToSession(state, makeSequencedEvent(99, "gen-old", "stale-gen"));

		const chunkGate = createDeferred<void>();
		async function* transcript(): AsyncGenerator<Buffer> {
			await chunkGate.promise;
			yield Buffer.from('{"type":"session_snapshot_chunk"}');
		}

		// Snapshot captures state up through sequence 2 (gen-live).
		const snapshotResult: DaemonAttachResult = {
			protocol: DAEMON_PROTOCOL_INFO,
			activeSessionId,
			snapshot: {
				activeSessionId,
				summary: makeSummary(activeSessionId),
				state: { activeSessionId, sessionId: "sess-1" } as DaemonAttachResult["snapshot"]["state"],
				messages: [],
				lastEventSequence: 2,
				lastEventCursor: { generation: "gen-live", sequence: 2 },
			},
			replay: { status: "complete", toSequence: 2 },
			lastEventSequence: 2,
			lastEventCursor: { generation: "gen-live", sequence: 2 },
			snapshotStream: { id: "snap-2", messageCount: 0, targetChunkBytes: 512 * 1024 },
			client: { id: "sup", capabilities: ["chunked_snapshot"] },
		};

		const stream = internals.streamWorkerSnapshot(client, snapshotResult, transcript(), "attach", signal, true);
		// Post-snapshot events emitted during snapshot streaming.
		internals.broadcastToSession(state, makeSequencedEvent(3, "gen-live", "post-snap-3"));
		internals.broadcastToSession(state, makeSequencedEvent(4, "gen-live", "post-snap-4"));
		chunkGate.resolve();
		await stream;

		const decoder = new PrivateFrameDecoder(isDaemonWorkerFrameHeader);
		const frames = decoder.push(Buffer.concat(writtenChunks));
		const replayedEvents = frames
			.filter((frame) => frame.header.kind === "outbound" && frame.header.outboundType === "session_event")
			.map((frame) => JSON.parse(frame.payload.toString("utf8")) as { event: { name: string } });
		expect(replayedEvents.map((e) => e.event.name)).toEqual(["post-snap-3", "post-snap-4"]);
		socket.destroy();
	});

	it("Bug #7: createRuntime(continueRecent: true) acquires SessionLease before opening or repairing the target JSONL file", async () => {
		const root = createTempDir("prime-b2h-continue-lease-");
		const agentDir = join(root, "agent");
		const sessionsDir = join(agentDir, "sessions");
		const projectCwd = join(root, "project");
		mkdirSync(sessionsDir, { recursive: true });
		mkdirSync(projectCwd, { recursive: true });

		// Create a recent session file with trailing damage that SessionManager.open would repair & rewrite.
		const targetFile = join(sessionsDir, `${randomUUID()}.jsonl`);
		const originalContent = `${[
			JSON.stringify({
				type: "session",
				version: CURRENT_SESSION_VERSION,
				id: "recent-1",
				timestamp: "2026-06-01T10:00:00.000Z",
				cwd: projectCwd,
			}),
			JSON.stringify({
				type: "message",
				id: "u1",
				parentId: null,
				timestamp: "2026-06-01T10:00:01.000Z",
				message: userMsg("hello"),
			}),
			"{truncated-corrupt-line",
		].join("\n")}\n`;
		writeFileSync(targetFile, originalContent, "utf8");

		const prevLeases = process.env[SESSION_LEASES_ENABLED_ENV];
		process.env[SESSION_LEASES_ENABLED_ENV] = "1";
		const externalLease = acquireSessionLease(targetFile, agentDir, {
			[SESSION_LEASES_ENABLED_ENV]: "1",
			[SESSION_LEASE_OWNER_ID_ENV]: "other-worker",
		});
		expect(externalLease).toBeDefined();

		try {
			const daemon = new AgentDaemon(makeDaemonSocketPath(root, "cont"), {
				defaultSessionConfig: { cwd: projectCwd, agentDir, sessionDir: sessionsDir },
				createRuntime: vi.fn() as never,
			});
			const internals = daemon as unknown as {
				createRuntime(command: Extract<DaemonCommand, { type: "create" }>): Promise<ActiveSessionState>;
			};

			await expect(
				internals.createRuntime({
					type: "create",
					continueRecent: true,
					config: { cwd: projectCwd, agentDir, sessionDir: sessionsDir },
				}),
			).rejects.toThrow(SessionAlreadyActiveError);

			// Critical: the damaged JSONL file must NOT have been repaired or rewritten before lease failure!
			expect(readFileSync(targetFile, "utf8")).toBe(originalContent);
		} finally {
			externalLease?.release();
			if (prevLeases === undefined) delete process.env[SESSION_LEASES_ENABLED_ENV];
			else process.env[SESSION_LEASES_ENABLED_ENV] = prevLeases;
		}
	});
});

describe("Batch 2H: SessionLease durability and crash recovery (#8)", () => {
	const enabledEnv = (owner: string): NodeJS.ProcessEnv => ({
		[SESSION_LEASES_ENABLED_ENV]: "1",
		[SESSION_LEASE_OWNER_ID_ENV]: owner,
	});

	it("reclaims zero-byte and pre-boot corrupt owner.json files while still failing closed on fresh same-boot corruption", () => {
		const agentDir = createTempDir("prime-b2h-lease-");

		// 1. Zero-byte power-loss artifact is reclaimed cleanly.
		const zeroPath = canonicalSessionPath(join(agentDir, "zero.jsonl"));
		const zeroKey = createHash("sha256").update(zeroPath).digest("hex");
		const zeroLockDir = join(agentDir, "session-leases", `${zeroKey}.lock`);
		mkdirSync(zeroLockDir, { recursive: true });
		writeFileSync(join(zeroLockDir, "owner.json"), "");
		const zeroLease = acquireSessionLease(zeroPath, agentDir, enabledEnv("reclaimer-zero"));
		expect(zeroLease?.sessionPath).toBe(zeroPath);
		zeroLease?.release();

		// 2. Truncated/corrupt owner.json whose mtime predates the current OS boot is reclaimed cleanly.
		const preBootPath = canonicalSessionPath(join(agentDir, "preboot.jsonl"));
		const preBootKey = createHash("sha256").update(preBootPath).digest("hex");
		const preBootLockDir = join(agentDir, "session-leases", `${preBootKey}.lock`);
		mkdirSync(preBootLockDir, { recursive: true });
		const preBootOwnerPath = join(preBootLockDir, "owner.json");
		writeFileSync(preBootOwnerPath, '{"version":1,"token":"trunc');
		utimesSync(preBootOwnerPath, new Date(0), new Date(0));
		const preBootLease = acquireSessionLease(preBootPath, agentDir, enabledEnv("reclaimer-preboot"));
		expect(preBootLease?.sessionPath).toBe(preBootPath);
		preBootLease?.release();

		// 3. Fresh non-empty corrupt owner.json written during the current boot still fails closed.
		const freshPath = canonicalSessionPath(join(agentDir, "fresh-corrupt.jsonl"));
		const freshKey = createHash("sha256").update(freshPath).digest("hex");
		const freshLockDir = join(agentDir, "session-leases", `${freshKey}.lock`);
		mkdirSync(freshLockDir, { recursive: true });
		writeFileSync(join(freshLockDir, "owner.json"), '{"version":2,"future":"schema"}');
		expect(() => acquireSessionLease(freshPath, agentDir, enabledEnv("reclaimer-fresh"))).toThrow("Corrupt");
	});
});

describe("Batch 2H: Session bundle reliability (7fdbee0 #1.1, #1.2, #1.3, #1.5, #1.6)", () => {
	it("Bug #9 (1.1): mid-stream createTarGzArchive failure rejects cleanly without unhandledRejection or temp file leaks", async () => {
		const root = createTempDir("prime-b2h-tar-fail-");
		const srcFile = join(root, "changing.txt");
		writeFileSync(srcFile, "hello world", "utf8");
		const outPath = join(root, `out${SESSION_BUNDLE_EXTENSION}`);

		const unhandled: unknown[] = [];
		const onUnhandled = (reason: unknown) => {
			unhandled.push(reason);
		};
		process.on("unhandledRejection", onUnhandled);
		try {
			await expect(
				createTarGzArchive(outPath, [
					{ archivePath: "manifest.json", content: Buffer.from('{"ok":true}\n', "utf8") },
					{
						archivePath: "session.jsonl",
						sourcePath: srcFile,
						size: 9999, // triggers mid-stream size mismatch after stream has started
					},
				]),
			).rejects.toThrow(/changed size/i);

			// Yield one macrotask turn to confirm no stray unhandledRejection fires from destroyed fileOut.
			await new Promise<void>((resolveTick) => setImmediate(resolveTick));
			expect(unhandled).toEqual([]);
			expect(existsSync(outPath)).toBe(false);
		} finally {
			process.off("unhandledRejection", onUnhandled);
		}
	});

	it("Bug #10 (1.2) & Bug #12 (1.5): preserves runtime sub-<hex> childId for hydration, repairs legacy stripped bundles, and skips tombstoned/deleted subagents", async () => {
		const machineA = createTempDir("prime-b2h-bundle-a-");
		const agentDirA = join(machineA, "agent");
		const sessionsDirA = join(agentDirA, "sessions");
		const projectCwdA = join(machineA, "proj-a");
		mkdirSync(sessionsDirA, { recursive: true });
		mkdirSync(projectCwdA, { recursive: true });

		const rootId = "0195b000-0000-7000-8000-000000000001";
		const liveChildId = "0195b000-0000-7000-8000-000000000002";
		const tombChildId = "0195b000-0000-7000-8000-000000000003";
		const deletedDisplayChildId = "0195b000-0000-7000-8000-000000000004";

		const rootFile = join(sessionsDirA, `${rootId}.jsonl`);
		writeFileSync(
			rootFile,
			`${[
				JSON.stringify({
					type: "session",
					version: CURRENT_SESSION_VERSION,
					id: rootId,
					timestamp: "2026-06-01T10:00:00.000Z",
					cwd: projectCwdA,
				}),
				JSON.stringify({
					type: "message",
					id: "u1",
					parentId: null,
					timestamp: "2026-06-01T10:00:01.000Z",
					message: userMsg("parent task"),
				}),
			].join("\n")}\n`,
			"utf8",
		);

		const rootArtDir = getSessionArtifactPath(sessionsDirA, rootId);
		const writeSubagent = (
			dirName: string,
			childSessionId: string,
			sessionName: string,
			status: "completed" | "deleted",
		) => {
			const subDir = join(rootArtDir, dirName);
			mkdirSync(subDir, { recursive: true });
			const childFile = join(subDir, `${childSessionId}.jsonl`);
			writeFileSync(
				childFile,
				`${[
					JSON.stringify({
						type: "session",
						version: CURRENT_SESSION_VERSION,
						id: childSessionId,
						timestamp: "2026-06-01T10:01:00.000Z",
						cwd: projectCwdA,
						parentSession: rootFile,
						rlmDepth: 1,
					}),
					JSON.stringify({
						type: "message",
						id: "cu1",
						parentId: null,
						timestamp: "2026-06-01T10:01:01.000Z",
						message: userMsg(`task for ${sessionName}`),
					}),
				].join("\n")}\n`,
				"utf8",
			);
			writeFileSync(
				join(subDir, "rlm-subagent.json"),
				`${JSON.stringify({
					type: "rlm_subagent",
					childId: dirName, // Real runtime keeps the "sub-" prefix!
					sessionName,
					sessionDir: subDir,
					sessionFile: childFile,
					prompt: `prompt for ${sessionName}`,
					spawnCode: "await rlm.spawn('work')",
					model: { provider: "anthropic", modelId: "claude-sonnet-4-5" },
					status,
					createdAt: 1_780_308_060_000,
					updatedAt: "2026-06-01T10:02:00.000Z",
				})}\n`,
				"utf8",
			);
			return { subDir, childFile };
		};

		const liveSub = writeSubagent("sub-deadbeef", liveChildId, "live-worker", "completed");
		const tombSub = writeSubagent("sub-tomb0002", tombChildId, "tombstoned-worker", "completed");
		writeSubagent("sub-del00003", deletedDisplayChildId, "deleted-display-worker", "deleted");

		const ledgerA = new RlmSpawnLedger(agentDirA, sessionsDirA);
		await ledgerA.appendSpawn({
			childId: "sub-deadbeef",
			parent: rootFile,
			child: liveSub.childFile,
			depth: 1,
			name: "live-worker",
		});
		await ledgerA.appendSpawn({
			childId: "sub-tomb0002",
			parent: rootFile,
			child: tombSub.childFile,
			depth: 1,
			name: "tombstoned-worker",
		});
		await ledgerA.appendDelete({
			childId: "sub-tomb0002",
			child: tombSub.childFile,
			reason: "user",
		});
		await ledgerA.flush();

		const bundlePath = join(machineA, `runtime-sub${SESSION_BUNDLE_EXTENSION}`);
		const exported = await exportSessionBundle({ sessionPath: rootFile, outputPath: bundlePath });
		expect(exported.subagentCount).toBe(1);

		const inspected = await extractTarGzArchive(bundlePath, join(machineA, "inspect"));
		const manifest = JSON.parse(
			readFileSync(inspected.get("manifest.json")!.diskPath, "utf8"),
		) as SessionBundleManifest;
		expect(manifest.subagentEdges).toHaveLength(1);
		expect(manifest.subagentEdges[0]?.childId).toBe("sub-deadbeef");
		expect([...inspected.keys()].some((p) => p.includes("sub-tomb0002") || p.includes("sub-del00003"))).toBe(false);

		// Import on Machine B and verify display.childId === ledger edge.childId === "sub-deadbeef".
		const machineB = createTempDir("prime-b2h-bundle-b-");
		const agentDirB = join(machineB, "agent");
		const sessionsDirB = join(agentDirB, "sessions");
		const projectCwdB = join(machineB, "proj-b");
		mkdirSync(projectCwdB, { recursive: true });

		const imported = await importSessionBundle({
			inputPath: bundlePath,
			agentDir: agentDirB,
			sessionDir: sessionsDirB,
			cwdOverride: projectCwdB,
		});
		expect(imported.subagentCount).toBe(1);

		const ledgerB = new RlmSpawnLedger(agentDirB, sessionsDirB);
		const edgesB = await ledgerB.edges(false);
		expect(edgesB).toHaveLength(1);
		expect(edgesB[0]?.childId).toBe("sub-deadbeef");

		const importedDisplay = JSON.parse(
			readFileSync(
				join(getSessionArtifactPath(sessionsDirB, imported.sessionId), "sub-deadbeef", "rlm-subagent.json"),
				"utf8",
			),
		) as { childId: string; prompt?: string; spawnCode?: string; model?: { provider: string; modelId: string } };
		expect(importedDisplay.childId).toBe(edgesB[0]?.childId);
		expect(importedDisplay.prompt).toBe("prompt for live-worker");
		expect(importedDisplay.spawnCode).toBe("await rlm.spawn('work')");
		expect(importedDisplay.model).toEqual({ provider: "anthropic", modelId: "claude-sonnet-4-5" });

		// Also verify backward-compatible import of a legacy pre-fix bundle whose manifest stripped "sub-".
		const legacyManifest: SessionBundleManifest = {
			...manifest,
			subagentEdges: manifest.subagentEdges.map((edge) => ({ ...edge, childId: "deadbeef" })),
		};
		const legacyBundlePath = join(machineA, `legacy-stripped${SESSION_BUNDLE_EXTENSION}`);
		await createTarGzArchive(legacyBundlePath, [
			{ archivePath: "manifest.json", content: Buffer.from(`${JSON.stringify(legacyManifest, null, 2)}\n`, "utf8") },
			...[...inspected.entries()]
				.filter(([archivePath]) => archivePath !== "manifest.json")
				.map(([archivePath, file]) => ({ archivePath, sourcePath: file.diskPath, size: file.size })),
		]);

		const machineC = createTempDir("prime-b2h-bundle-c-");
		const agentDirC = join(machineC, "agent");
		const sessionsDirC = join(agentDirC, "sessions");
		const importedLegacy = await importSessionBundle({
			inputPath: legacyBundlePath,
			agentDir: agentDirC,
			sessionDir: sessionsDirC,
			cwdOverride: projectCwdB,
		});
		const edgesC = await new RlmSpawnLedger(agentDirC, sessionsDirC).edges(false);
		expect(edgesC).toHaveLength(1);
		expect(edgesC[0]?.childId).toBe("sub-deadbeef");
		const legacyDisplay = JSON.parse(
			readFileSync(
				join(getSessionArtifactPath(sessionsDirC, importedLegacy.sessionId), "sub-deadbeef", "rlm-subagent.json"),
				"utf8",
			),
		) as { childId: string };
		expect(legacyDisplay.childId).toBe("sub-deadbeef");
	});

	it("Bug #11 (1.3): falls back locally against v0.9.8 daemons without session_bundle, and NEVER masks security/validation errors", async () => {
		const root = createTempDir("prime-b2h-v098-fallback-");
		const agentDir = join(root, "agent");
		const sessionsDir = join(agentDir, "sessions");
		const projectCwd = join(root, "project");
		mkdirSync(sessionsDir, { recursive: true });
		mkdirSync(projectCwd, { recursive: true });

		const mgr = SessionManager.create(projectCwd, sessionsDir);
		mgr.appendMessage(userMsg("hello from v0.9.8"));
		mgr.appendMessage(assistantMsg("hi"));
		mgr.flushNow();
		const sessionFile = mgr.getSessionFile()!;

		// Tight error classification check: security/format errors containing "unsupported" must NEVER match.
		expect(
			isUnsupportedSessionBundleCommand(
				new Error('Unsupported or unsafe tar entry type "2" for "evil"'),
				"import_session_bundle",
			),
		).toBe(false);
		expect(
			isUnsupportedSessionBundleCommand(
				new Error("Unsupported session bundle formatVersion: 99 (expected 1)"),
				"import_session_bundle",
			),
		).toBe(false);
		expect(
			isUnsupportedSessionBundleCommand(
				new DaemonCapabilityUnavailableError("import_session_bundle", "session_bundle"),
				"import_session_bundle",
			),
		).toBe(true);
		expect(
			isUnsupportedSessionBundleCommand(
				new Error("Unknown daemon command: export_session_bundle"),
				"export_session_bundle",
			),
		).toBe(true);

		// 1. External v0.9.8 daemon (supportsServerCapability("session_bundle") === false): falls back locally.
		const mockV098Client = {
			supportsServerCapability: vi.fn(() => false),
			request: vi.fn(async () => {
				throw new Error("should not call daemon RPC when capability is absent");
			}),
			onMessage: vi.fn(() => () => {}),
			onClose: vi.fn(() => () => {}),
		} as unknown as DaemonTransportClient;

		const v098Conn = new DaemonAgentConnection(mockV098Client, "active-v098");
		(v098Conn as unknown as { attachedSessionFile?: string }).attachedSessionFile = sessionFile;
		(v098Conn as unknown as { latestSnapshot?: { state: { cwd: string } } }).latestSnapshot = {
			state: { cwd: projectCwd },
		};

		const exported = await v098Conn.exportSessionBundle({ outputPath: "v098-backup.prime-session" });
		expect(resolve(exported.outputPath)).toBe(resolve(join(projectCwd, "v098-backup.prime-session")));
		expect(existsSync(exported.outputPath)).toBe(true);
		expect(exported.warnings.some((w) => w.includes("does not support session_bundle"))).toBe(true);

		const imported = await v098Conn.importSessionBundle({
			inputPath: exported.outputPath,
			cwdOverride: ".",
		});
		expect(existsSync(imported.sessionPath)).toBe(true);
		expect(resolve(dirname(imported.sessionPath))).toBe(resolve(sessionsDir));
		expect(resolve(imported.cwd)).toBe(resolve(projectCwd));

		// 2. Rev-33 daemon rejecting a malicious/future bundle with "Unsupported...": MUST rethrow, NOT fall back.
		const mockRev33Client = {
			supportsServerCapability: vi.fn(() => true),
			request: vi.fn(
				async (): Promise<DaemonResponse> => ({
					type: "response",
					command: "import_session_bundle",
					success: false,
					error: 'Unsupported or unsafe tar entry type "2" for "evil-link"',
				}),
			),
			onMessage: vi.fn(() => () => {}),
			onClose: vi.fn(() => () => {}),
		} as unknown as DaemonTransportClient;
		const rev33Conn = new DaemonAgentConnection(mockRev33Client, "active-r33");
		(rev33Conn as unknown as { latestSnapshot?: { state: { cwd: string } } }).latestSnapshot = {
			state: { cwd: projectCwd },
		};

		await expect(
			rev33Conn.importSessionBundle({ inputPath: exported.outputPath, sessionDir: sessionsDir }),
		).rejects.toThrow(/Unsupported or unsafe tar entry type/);
	});

	it("Bug #13 (1.6): resolves relative /export --bundle paths and --cwd overrides against client/session CWD instead of daemon process.cwd()", async () => {
		const root = createTempDir("prime-b2h-rel-cwd-");
		const daemonLaunchDir = join(root, "daemon-cwd");
		const sessionCwd = join(root, "session-workspace");
		const tuiCwd = join(root, "tui-terminal-cwd");
		const subProjectDir = join(tuiCwd, "rel-proj");
		const daemonSubProjectDir = join(sessionCwd, "daemon-rel-proj");
		const agentDir = join(root, "agent");
		const sessionsDir = join(agentDir, "sessions");
		for (const d of [daemonLaunchDir, sessionCwd, tuiCwd, subProjectDir, daemonSubProjectDir, sessionsDir]) {
			mkdirSync(d, { recursive: true });
		}

		const mgr = SessionManager.create(sessionCwd, sessionsDir);
		mgr.appendSessionInfo("Workspace Session");
		mgr.appendMessage(userMsg("hello workspace"));
		mgr.appendMessage(assistantMsg("world"));
		mgr.flushNow();
		const sessionFile = mgr.getSessionFile()!;

		// Part A: AgentDaemon RPC with relative outputPath, omitted outputPath, and relative cwdOverride
		// while daemon process.cwd() is daemonLaunchDir (NOT sessionCwd).
		const socketPath = makeDaemonSocketPath(root, "rel-rpc");
		const daemon = new AgentDaemon(socketPath, {
			defaultSessionConfig: { cwd: sessionCwd, agentDir, sessionDir: sessionsDir },
			createRuntime: vi.fn() as never,
		});
		const prevCwd = process.cwd();
		process.chdir(daemonLaunchDir);
		await daemon.start();
		const client = new DaemonClient(socketPath);
		await client.connect();
		try {
			await client.waitForHello();

			const relExportResp = await client.request({
				type: "export_session_bundle",
				sessionPath: sessionFile,
				outputPath: "relative-out.prime-session",
			});
			expect(relExportResp.success).toBe(true);
			if (relExportResp.success) {
				const data = relExportResp.data as { outputPath: string };
				expect(resolve(data.outputPath)).toBe(resolve(join(sessionCwd, "relative-out.prime-session")));
				expect(existsSync(data.outputPath)).toBe(true);
				expect(existsSync(join(daemonLaunchDir, "relative-out.prime-session"))).toBe(false);
			}

			const defaultExportResp = await client.request({
				type: "export_session_bundle",
				sessionPath: sessionFile,
			});
			expect(defaultExportResp.success).toBe(true);
			let exportedBundle = "";
			if (defaultExportResp.success) {
				const data = defaultExportResp.data as { outputPath: string };
				exportedBundle = data.outputPath;
				expect(resolve(dirname(data.outputPath))).toBe(resolve(sessionCwd));
				expect(existsSync(data.outputPath)).toBe(true);
			}

			const relImportResp = await client.request({
				type: "import_session_bundle",
				inputPath: exportedBundle,
				cwdOverride: "./daemon-rel-proj",
			});
			expect(relImportResp.success).toBe(true);
			if (relImportResp.success) {
				const data = relImportResp.data as { cwd: string; sessionPath: string };
				expect(resolve(data.cwd)).toBe(resolve(daemonSubProjectDir));
				expect(existsSync(data.sessionPath)).toBe(true);
			}

			// Part B: TUI InteractiveMode /export --bundle and /import resolve relative paths against TUI process.cwd()
			// and fall back locally on DaemonCapabilityUnavailableError.
			process.chdir(tuiCwd);
			const exportedCalls: Array<Record<string, unknown>> = [];
			const importedCalls: Array<Record<string, unknown>> = [];
			const statuses: string[] = [];
			const errors: string[] = [];

			const fakeInteractive = Object.create(InteractiveMode.prototype) as {
				handleExportCommand(text: string): Promise<void>;
				handleImportCommand(text: string): Promise<void>;
				agentConnection: Record<string, unknown>;
				connectionState: { sessionFile: string; sessionId: string; sessionName: string };
				getCurrentSessionName: () => string;
				showStatus: (msg: string) => void;
				showWarning: (msg: string) => void;
				showError: (msg: string) => void;
				showExtensionConfirm: () => Promise<boolean>;
				stopWorkingLoader: () => void;
				renderCurrentSessionState: () => Promise<void>;
			};
			fakeInteractive.connectionState = {
				sessionFile,
				sessionId: mgr.getSessionId(),
				sessionName: "Workspace Session",
			};
			fakeInteractive.getCurrentSessionName = () => "Workspace Session";
			fakeInteractive.showStatus = (msg) => statuses.push(msg);
			fakeInteractive.showWarning = () => {};
			fakeInteractive.showError = (msg) => errors.push(msg);
			fakeInteractive.showExtensionConfirm = async () => true;
			fakeInteractive.stopWorkingLoader = () => {};
			fakeInteractive.renderCurrentSessionState = async () => {};
			fakeInteractive.agentConnection = {
				getState: async () => fakeInteractive.connectionState,
				exportSessionBundle: async (opts: Record<string, unknown>) => {
					exportedCalls.push(opts);
					throw new DaemonCapabilityUnavailableError("export_session_bundle", "session_bundle");
				},
				importSessionBundle: async (opts: Record<string, unknown>) => {
					importedCalls.push(opts);
					throw new DaemonCapabilityUnavailableError("import_session_bundle", "session_bundle");
				},
				switchSession: async () => ({ cancelled: false }),
			};

			await fakeInteractive.handleExportCommand("/export --bundle tui-rel.prime-session");
			expect(errors).toEqual([]);
			expect(exportedCalls[0]?.outputPath).toBe(resolve(join(tuiCwd, "tui-rel.prime-session")));
			expect(existsSync(join(tuiCwd, "tui-rel.prime-session"))).toBe(true);

			// Default /export --bundle (no path) also resolves against TUI process.cwd()!
			await fakeInteractive.handleExportCommand("/export --bundle");
			expect(errors).toEqual([]);
			const defaultTuiPath = exportedCalls[1]?.outputPath as string;
			expect(resolve(dirname(defaultTuiPath))).toBe(resolve(tuiCwd));
			expect(basename(defaultTuiPath)).toMatch(/^Workspace-Session-\d{8}-\d{6}\.prime-session$/);
			expect(existsSync(defaultTuiPath)).toBe(true);

			// /import with relative --cwd resolves against TUI process.cwd() and succeeds via local fallback.
			await fakeInteractive.handleImportCommand("/import tui-rel.prime-session --cwd ./rel-proj");
			expect(errors).toEqual([]);
			expect(importedCalls[0]?.inputPath).toBe(resolve(join(tuiCwd, "tui-rel.prime-session")));
			expect(importedCalls[0]?.cwdOverride).toBe(resolve(subProjectDir));
			expect(statuses.some((s) => s.includes(resolve(subProjectDir)))).toBe(true);
		} finally {
			process.chdir(prevCwd);
			client.close();
			await stopDaemon(daemon);
		}
	});
});
