import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { SessionManager } from "../../coding-agent/src/core/session-manager.js";
import type {
	AgentConnectionEvent,
	AgentConnectionState,
} from "../../coding-agent/src/modes/agent-connection/types.js";
import { type BridgeDaemonClient, type BridgeSessionConnection, DaemonBridge } from "../src/daemon-bridge.js";

function createPersistedSessionFile(
	dir: string,
	cwd: string,
): { sessionFile: string; sessionId: string; userEntryId: string } {
	const sm = SessionManager.create(cwd, dir);
	const userEntryId = sm.appendMessage({
		role: "user",
		content: [{ type: "text", text: "run x = 1 + 1" }],
		timestamp: Date.now(),
	});
	sm.appendMessage({
		role: "assistant",
		content: [
			{ type: "text", text: "Running Python now." },
			{ type: "toolCall", id: "tc-old-1", name: "ipython", arguments: { code: "x = 1 + 1\nprint(x)" } },
		],
		api: "openai-responses",
		provider: "test",
		model: "test-model",
		usage: {
			input: 100,
			output: 25,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 125,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason: "toolUse",
		timestamp: Date.now(),
	});
	sm.appendMessage({
		role: "toolResult",
		toolCallId: "tc-old-1",
		toolName: "ipython",
		content: [{ type: "text", text: "2\n" }],
		details: { stdout: "2\n", status: "ok" },
		isError: false,
		timestamp: Date.now(),
	});
	const sessionFile = sm.getSessionFile();
	assert.ok(sessionFile && existsSync(sessionFile), "source session file must be persisted on disk");
	return { sessionFile, sessionId: sm.getSessionId(), userEntryId };
}

interface FakeSessionRuntime {
	state: AgentConnectionState;
	messages: unknown[];
	prompts: string[];
	listeners: Set<(event: AgentConnectionEvent) => void>;
	connection: BridgeSessionConnection;
	emit: (event: AgentConnectionEvent) => void;
}

function makeFakeRuntime(
	initial: { activeSessionId: string; sessionId: string; sessionFile: string; cwd: string },
	messages: unknown[],
	onFork?: (
		entryId: string,
		options?: { position?: "before" | "at" },
	) => Promise<{ cancelled: boolean; selectedText?: string }>,
): FakeSessionRuntime {
	const listeners = new Set<(event: AgentConnectionEvent) => void>();
	const prompts: string[] = [];
	const rt: FakeSessionRuntime = {
		state: {
			activeSessionId: initial.activeSessionId,
			sessionId: initial.sessionId,
			sessionFile: initial.sessionFile,
			cwd: initial.cwd,
			thinkingLevel: "off",
			isStreaming: false,
			isCompacting: false,
			steeringMode: "all",
			followUpMode: "all",
			autoCompactionEnabled: true,
			autoRetryEnabled: true,
			retryInProgress: false,
			retryAttempt: 0,
			messageCount: messages.length,
			pendingMessageCount: 0,
		},
		messages,
		prompts,
		listeners,
		emit(event: AgentConnectionEvent) {
			for (const fn of [...listeners]) fn(event);
		},
		connection: {
			subscribe(listener) {
				listeners.add(listener);
				return () => {
					listeners.delete(listener);
				};
			},
			async getState() {
				return { ...rt.state };
			},
			async getInitialSnapshot() {
				return { state: { ...rt.state }, messages: [...rt.messages] } as never;
			},
			async getMessages() {
				return [...rt.messages];
			},
			async getSessionStats() {
				return {
					totalMessages: rt.messages.length,
					contextUsage: { tokens: 125, contextWindow: 1000, percent: 12.5 },
				};
			},
			async prompt(text) {
				prompts.push(text);
			},
			async abort() {},
			async setModel() {
				return {} as never;
			},
			async setThinkingLevel() {},
			async setSessionName() {},
			async renameSavedSession() {},
			async newSession() {
				return { cancelled: false };
			},
			async switchSession() {
				return { cancelled: false };
			},
			async fork(entryId, options) {
				if (onFork) return onFork(entryId, options);
				return { cancelled: false };
			},
			async compact() {
				return {};
			},
			async listSessions() {
				return [];
			},
			async watchSession() {
				return undefined;
			},
			async sendExtensionUIResponse() {},
			async dispose() {
				listeners.clear();
			},
		},
	};
	return rt;
}

test("session.fork without entryId creates an independent forked session and keeps code/history streams isolated", async () => {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "pa-fork-iso-")));
	const prevSocket = process.env.PA_DAEMON_SOCKET;
	const prevPrefs = process.env.PA_DESKTOP_PREFS_PATH;
	process.env.PA_DAEMON_SOCKET =
		process.platform === "win32" ? "\\\\.\\pipe\\pa-fork-iso-test-inert" : join(dir, "inert.sock");
	process.env.PA_DESKTOP_PREFS_PATH = join(dir, "gui-desktop-prefs.json");
	try {
		const workDir = join(dir, "workspace");
		const sessionDir = join(dir, "sessions");
		const source = createPersistedSessionFile(sessionDir, workDir);
		const sourceMessages = SessionManager.open(source.sessionFile, sessionDir).buildSessionContext().messages;

		const runtimes = new Map<string, FakeSessionRuntime>();
		const oldRt = makeFakeRuntime(
			{
				activeSessionId: "act-old",
				sessionId: source.sessionId,
				sessionFile: source.sessionFile,
				cwd: workDir,
			},
			sourceMessages,
		);
		runtimes.set("act-old", oldRt);

		let nextActiveNum = 1;
		const fakeClient: BridgeDaemonClient = {
			isConnected: true,
			async connect() {},
			close() {},
			onClose: () => () => {},
			async waitForHello() {
				return {};
			},
			async request(cmd) {
				if (cmd.type === "list") {
					return {
						success: true,
						data: {
							sessions: [...runtimes.values()].map((rt) => ({
								id: rt.state.activeSessionId,
								activeSessionId: rt.state.activeSessionId,
								sessionId: rt.state.sessionId,
								sessionFile: rt.state.sessionFile,
								cwd: rt.state.cwd,
								messageCount: rt.messages.length,
							})),
						},
					};
				}
				if (cmd.type === "get_session_tree") {
					const rt = runtimes.get(String(cmd.activeSessionId ?? ""));
					const sm = rt?.state.sessionFile ? SessionManager.open(rt.state.sessionFile, sessionDir) : undefined;
					return { success: true, data: { leafId: sm?.getLeafId() ?? null, flatNodes: [] } };
				}
				if (cmd.type === "create") {
					const sessionPath = String(cmd.sessionPath ?? "");
					const sm = SessionManager.open(sessionPath, sessionDir);
					const activeSessionId = `act-fork-${nextActiveNum++}`;
					const rt = makeFakeRuntime(
						{
							activeSessionId,
							sessionId: sm.getSessionId(),
							sessionFile: sessionPath,
							cwd: sm.getCwd(),
						},
						sm.buildSessionContext().messages,
					);
					runtimes.set(activeSessionId, rt);
					return {
						success: true,
						data: {
							id: activeSessionId,
							activeSessionId,
							sessionId: rt.state.sessionId,
							sessionFile: sessionPath,
							cwd: rt.state.cwd,
						},
					};
				}
				if (cmd.type === "get_messages") {
					const rt = runtimes.get(String(cmd.activeSessionId ?? ""));
					return { success: true, data: { messages: rt?.messages ?? [] } };
				}
				return { success: true, data: {} };
			},
		};

		const pushed: Array<{ event: string; data: unknown; sessionId?: string }> = [];
		const bridge = new DaemonBridge({
			createClient: () => fakeClient,
			ensureDaemon: async () => {},
			attach: async (_client, activeSessionId) => {
				const rt = runtimes.get(activeSessionId);
				if (!rt) throw new Error(`unexpected attach ${activeSessionId}`);
				return rt.connection;
			},
		});
		bridge.setEventSink((ev) => {
			pushed.push({ event: ev.event, data: ev.data, sessionId: ev.sessionId });
		});

		await bridge.handleRequest("daemon.connect", { cwd: workDir, activeSessionId: "act-old" });
		const forkRes = (await bridge.handleRequest("session.fork", {
			sessionId: "act-old",
			cwd: workDir,
		})) as Record<string, unknown>;

		const forkActiveId = String(forkRes.activeSessionId ?? "");
		const forkPath = String(forkRes.sessionPath ?? "");
		assert.notEqual(forkActiveId, "act-old", "sidebar fork must allocate a distinct activeSessionId");
		assert.ok(forkPath && existsSync(forkPath), "forked session file must exist on disk");
		assert.equal(
			dirname(forkPath),
			dirname(source.sessionFile),
			"forked session file must remain in source sessionDir",
		);
		assert.notEqual(forkPath, source.sessionFile);
		assert.equal(oldRt.state.sessionFile, source.sessionFile, "old session must remain untouched");

		const forkRt = runtimes.get(forkActiveId);
		assert.ok(forkRt, "forked runtime must be registered");
		assert.notEqual(
			forkRt.state.sessionId,
			oldRt.state.sessionId,
			"forked session must have distinct persistent sessionId",
		);

		// Forked session history must include the copied conversation context.
		const forkHist = (await bridge.handleRequest("session.history", { sessionId: forkActiveId })) as {
			activeSessionId: string;
			messages: unknown[];
		};
		assert.equal(forkHist.activeSessionId, forkActiveId);
		assert.equal(forkHist.messages.length, sourceMessages.length);

		// Tool/code execution events from the forked session must tag ONLY forkActiveId, never act-old.
		pushed.length = 0;
		forkRt.emit({
			type: "session_event",
			event: {
				type: "tool_execution_start",
				toolCallId: "tc-fork-new",
				toolName: "ipython",
				args: { code: "print('fork-cell')" },
			},
		} as AgentConnectionEvent);
		forkRt.emit({
			type: "session_event",
			event: {
				type: "tool_execution_end",
				toolCallId: "tc-fork-new",
				toolName: "ipython",
				isError: false,
				result: {
					content: [{ type: "text", text: "fork-cell\n" }],
					details: { stdout: "fork-cell\n", status: "ok" },
				},
			},
		} as AgentConnectionEvent);

		forkRt.emit({
			type: "session_event",
			event: { type: "user_python_start", runId: "run-fork-1", code: "y = 42" },
		} as unknown as AgentConnectionEvent);
		forkRt.emit({
			type: "session_event",
			event: { type: "user_python_end", runId: "run-fork-1", result: { stdout: "42\n", status: "ok" } },
		} as unknown as AgentConnectionEvent);
		oldRt.emit({
			type: "session_event",
			event: {
				type: "tool_execution_start",
				toolCallId: "tc-old-after-fork",
				toolName: "ipython",
				args: { code: "print('old-cell')" },
			},
		} as AgentConnectionEvent);

		const sessionEvents = pushed.filter((p) => p.event === "session.event");
		const forkEvents = sessionEvents.filter((p) => p.sessionId === forkActiveId);
		const oldEvents = sessionEvents.filter((p) => p.sessionId === "act-old");
		assert.equal(forkEvents.length, 4, "forked session must receive all 4 of its tool/python events");
		assert.equal(oldEvents.length, 1, "old session must receive only its own event");
		for (const ev of forkEvents) {
			assert.equal((ev.data as Record<string, unknown>).activeSessionId, forkActiveId);
		}
		assert.equal((oldEvents[0]!.data as Record<string, unknown>).activeSessionId, "act-old");

		// Both sessions remain independently promptable.
		await bridge.handleRequest("prompt.send", { sessionId: "act-old", text: "continue old" });
		await bridge.handleRequest("prompt.send", { sessionId: forkActiveId, text: "continue fork" });
		assert.deepEqual(oldRt.prompts, ["continue old"]);
		assert.deepEqual(forkRt.prompts, ["continue fork"]);

		await bridge.dispose();
	} finally {
		if (prevSocket === undefined) delete process.env.PA_DAEMON_SOCKET;
		else process.env.PA_DAEMON_SOCKET = prevSocket;
		if (prevPrefs === undefined) delete process.env.PA_DESKTOP_PREFS_PATH;
		else process.env.PA_DESKTOP_PREFS_PATH = prevPrefs;
		rmSync(dir, { recursive: true, force: true });
	}
});

test("in-place session.fork (explicit entryId) prunes stale sessionAliases so reopening old session never collides", async () => {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "pa-fork-inplace-")));
	const prevSocket = process.env.PA_DAEMON_SOCKET;
	const prevPrefs = process.env.PA_DESKTOP_PREFS_PATH;
	process.env.PA_DAEMON_SOCKET =
		process.platform === "win32" ? "\\\\.\\pipe\\pa-fork-inplace-test-inert" : join(dir, "inert.sock");
	process.env.PA_DESKTOP_PREFS_PATH = join(dir, "gui-desktop-prefs.json");
	try {
		const workDir = join(dir, "workspace");
		const sessionDir = join(dir, "sessions");
		const source = createPersistedSessionFile(sessionDir, workDir);
		const oldMessages = SessionManager.open(source.sessionFile, sessionDir).buildSessionContext().messages;

		// Create a distinct forked file on disk representing the in-place fork result.
		const forkedSm = SessionManager.forkFrom(source.sessionFile, workDir, sessionDir);
		const forkedFile = forkedSm.getSessionFile()!;
		const forkedPsid = forkedSm.getSessionId();
		const forkedMessages = forkedSm.buildSessionContext().messages;

		const runtimes = new Map<string, FakeSessionRuntime>();
		const slotRt = makeFakeRuntime(
			{
				activeSessionId: "act-slot",
				sessionId: source.sessionId,
				sessionFile: source.sessionFile,
				cwd: workDir,
			},
			oldMessages,
			async () => {
				slotRt.state = {
					...slotRt.state,
					sessionId: forkedPsid,
					sessionFile: forkedFile,
				};
				slotRt.messages = forkedMessages;
				slotRt.emit({
					type: "session_replaced",
					state: { ...slotRt.state },
					messages: forkedMessages,
				} as AgentConnectionEvent);
				return { cancelled: false, selectedText: "run x = 1 + 1" };
			},
		);
		runtimes.set("act-slot", slotRt);

		const fakeClient: BridgeDaemonClient = {
			isConnected: true,
			async connect() {},
			close() {},
			onClose: () => () => {},
			async waitForHello() {
				return {};
			},
			async request(cmd) {
				if (cmd.type === "list") {
					return {
						success: true,
						data: {
							sessions: [...runtimes.values()].map((rt) => ({
								id: rt.state.activeSessionId,
								activeSessionId: rt.state.activeSessionId,
								sessionId: rt.state.sessionId,
								sessionFile: rt.state.sessionFile,
								cwd: rt.state.cwd,
							})),
						},
					};
				}
				if (cmd.type === "create") {
					const sessionPath = String(cmd.sessionPath ?? "");
					const sm = SessionManager.open(sessionPath, sessionDir);
					const reopenedRt = makeFakeRuntime(
						{
							activeSessionId: "act-old-reopened",
							sessionId: sm.getSessionId(),
							sessionFile: sessionPath,
							cwd: sm.getCwd(),
						},
						sm.buildSessionContext().messages,
					);
					runtimes.set("act-old-reopened", reopenedRt);
					return {
						success: true,
						data: {
							id: "act-old-reopened",
							activeSessionId: "act-old-reopened",
							sessionId: reopenedRt.state.sessionId,
							sessionFile: sessionPath,
							cwd: reopenedRt.state.cwd,
						},
					};
				}
				if (cmd.type === "get_messages") {
					const rt = runtimes.get(String(cmd.activeSessionId ?? ""));
					return { success: true, data: { messages: rt?.messages ?? [] } };
				}
				return { success: true, data: {} };
			},
		};

		const bridge = new DaemonBridge({
			createClient: () => fakeClient,
			ensureDaemon: async () => {},
			attach: async (_client, activeSessionId) => {
				const rt = runtimes.get(activeSessionId);
				if (!rt) throw new Error(`unexpected attach ${activeSessionId}`);
				return rt.connection;
			},
		});

		await bridge.handleRequest("daemon.connect", { cwd: workDir, activeSessionId: "act-slot" });
		const forkRes = (await bridge.handleRequest("session.fork", {
			sessionId: "act-slot",
			entryId: source.userEntryId,
			position: "before",
		})) as Record<string, unknown>;

		assert.equal(forkRes.cancelled, false);
		assert.equal(forkRes.activeSessionId, "act-slot");
		assert.equal(forkRes.sessionId, forkedPsid);
		assert.equal(forkRes.sessionPath, forkedFile);

		// Old persistent sessionId must NO LONGER resolve to the replaced forked entry.
		await assert.rejects(
			() => bridge.handleRequest("prompt.send", { sessionId: source.sessionId, text: "should not hit fork" }),
			/session_not_found|not attached/i,
		);
		assert.deepEqual(
			slotRt.prompts,
			[],
			"prompt addressed to old persistent sessionId must never reach forked session",
		);

		// Reopening the old session file must attach cleanly as its own runtime and route prompts separately.
		const reopened = (await bridge.handleRequest("session.open", {
			sessionPath: source.sessionFile,
			cwd: workDir,
		})) as Record<string, unknown>;
		assert.equal(reopened.activeSessionId, "act-old-reopened");

		await bridge.handleRequest("prompt.send", { sessionId: source.sessionId, text: "to old by psid" });
		await bridge.handleRequest("prompt.send", { sessionId: forkedPsid, text: "to fork by psid" });
		assert.deepEqual(runtimes.get("act-old-reopened")?.prompts, ["to old by psid"]);
		assert.deepEqual(slotRt.prompts, ["to fork by psid"]);

		await bridge.dispose();
	} finally {
		if (prevSocket === undefined) delete process.env.PA_DAEMON_SOCKET;
		else process.env.PA_DAEMON_SOCKET = prevSocket;
		if (prevPrefs === undefined) delete process.env.PA_DESKTOP_PREFS_PATH;
		else process.env.PA_DESKTOP_PREFS_PATH = prevPrefs;
		rmSync(dir, { recursive: true, force: true });
	}
});

test("same-session session_resynced emits lightweight session.resynced without triggering session.replaced", async () => {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "pa-resync-isolation-")));
	const sessionDir = join(dir, "sessions");
	const workDir = join(dir, "work");
	mkdirSync(sessionDir, { recursive: true });
	mkdirSync(workDir, { recursive: true });

	const prevSocket = process.env.PA_DAEMON_SOCKET;
	const prevPrefs = process.env.PA_DESKTOP_PREFS_PATH;
	process.env.PA_DAEMON_SOCKET = join(dir, "daemon.sock");
	process.env.PA_DESKTOP_PREFS_PATH = join(dir, "prefs.json");

	try {
		const rt = makeFakeRuntime(
			{
				activeSessionId: "act-py",
				sessionId: "ps-py-1",
				sessionFile: join(sessionDir, "ps-py-1.jsonl"),
				cwd: workDir,
			},
			[
				{ role: "user", content: [{ type: "text", text: "historical turn 1" }] },
				{ role: "assistant", content: [{ type: "text", text: "historical answer 1" }] },
			],
		);
		const fakeClient: BridgeDaemonClient = {
			isConnected: true,
			async connect() {},
			close() {},
			onClose: () => () => {},
			async waitForHello() {
				return {};
			},
			async request(cmd) {
				if (cmd.type === "list") {
					return {
						success: true,
						data: {
							sessions: [
								{
									id: "act-py",
									activeSessionId: "act-py",
									sessionId: rt.state.sessionId,
									sessionFile: rt.state.sessionFile,
									cwd: workDir,
								},
							],
						},
					};
				}
				return { success: true, data: {} };
			},
		};

		const pushed: Array<{ event: string; sessionId?: string; data: Record<string, unknown> }> = [];
		const bridge = new DaemonBridge({
			createClient: () => fakeClient,
			ensureDaemon: async () => {},
			attach: async () => rt.connection,
		});
		bridge.setEventSink((ev) => {
			pushed.push({
				event: ev.event,
				sessionId: ev.sessionId,
				data: (ev.data ?? {}) as Record<string, unknown>,
			});
		});

		await bridge.handleRequest("daemon.connect", { cwd: workDir, activeSessionId: "act-py" });
		pushed.length = 0;

		// 1) Mid-turn session_resynced for the SAME persistent sessionId (e.g. after >16 KiB tool output)
		rt.emit({
			type: "session_resynced",
			snapshot: {
				state: { ...rt.state, isStreaming: true },
				messages: rt.messages,
			},
		} as unknown as AgentConnectionEvent);

		const resyncEvents = pushed.filter((e) => e.event === "session.resynced");
		const replacedAfterSameResync = pushed.filter((e) => e.event === "session.replaced");
		assert.equal(resyncEvents.length, 1, "same-session resync must emit session.resynced");
		assert.equal(replacedAfterSameResync.length, 0, "same-session resync must NEVER emit session.replaced");
		assert.equal(resyncEvents[0]!.data.isStreaming, true);
		assert.equal(resyncEvents[0]!.data.messageCount, 2);
		assert.equal("snapshot" in resyncEvents[0]!.data, false, "must not dump full snapshot messages over pipe");
		assert.equal("messages" in resyncEvents[0]!.data, false, "must not dump messages array over pipe");

		// 2) session_resynced whose persistent sessionId actually changed MUST upgrade to session.replaced
		pushed.length = 0;
		rt.state = { ...rt.state, sessionId: "ps-py-swapped", isStreaming: false };
		rt.emit({
			type: "session_resynced",
			snapshot: {
				state: { ...rt.state },
				messages: [],
			},
		} as unknown as AgentConnectionEvent);

		const upgradedReplaced = pushed.filter((e) => e.event === "session.replaced");
		assert.equal(upgradedReplaced.length, 1, "resync with changed persistent sessionId must emit session.replaced");
		assert.equal((upgradedReplaced[0]!.data.state as Record<string, unknown>)?.sessionId, "ps-py-swapped");
		assert.equal("messages" in upgradedReplaced[0]!.data, false, "session.replaced must omit giant messages array");

		await bridge.dispose();
	} finally {
		if (prevSocket === undefined) delete process.env.PA_DAEMON_SOCKET;
		else process.env.PA_DAEMON_SOCKET = prevSocket;
		if (prevPrefs === undefined) delete process.env.PA_DESKTOP_PREFS_PATH;
		else process.env.PA_DESKTOP_PREFS_PATH = prevPrefs;
		rmSync(dir, { recursive: true, force: true });
	}
});
