import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import test from "node:test";
import { AgentDaemon } from "../../coding-agent/src/modes/daemon/daemon-mode.ts";
import { DaemonSupervisor } from "../../coding-agent/src/modes/daemon/daemon-supervisor.ts";
import { canonicalPath, DaemonBridge } from "../src/daemon-bridge.ts";
import {
	augmentDarwinPath,
	desktopDaemonEnv,
	desktopSessionDirForSocket,
	filterSessionsForDesktopAgentDir,
} from "../src/daemon-isolation.ts";
import { resolveDesktopDaemonSocket } from "../src/desktop-paths.ts";
import { defaultIsPidAlive, installParentExitWatchdog, parseParentWatchdogPid } from "../src/main.ts";

function withSavedEnv(keys: readonly string[], fn: () => Promise<void> | void): Promise<void> {
	const saved = new Map<string, string | undefined>();
	for (const k of keys) saved.set(k, process.env[k]);
	return Promise.resolve()
		.then(fn)
		.finally(() => {
			for (const [k, v] of saved.entries()) {
				if (v === undefined) delete process.env[k];
				else process.env[k] = v;
			}
		});
}

function makeFakeConnection(activeSessionId: string, opts?: { sessionId?: string; cwd?: string; sessionFile?: string }) {
	const watchedIds: string[] = [];
	let aborted = false;
	return {
		watchedIds,
		get aborted() {
			return aborted;
		},
		subscribe: () => () => {},
		getState: async () => ({
			activeSessionId,
			sessionId: opts?.sessionId ?? `psid-${activeSessionId}`,
			cwd: opts?.cwd ?? process.cwd(),
			sessionFile: opts?.sessionFile,
			model: { provider: "openai", id: "gpt-5" },
			thinkingLevel: "medium",
			isStreaming: false,
			isCompacting: false,
		}),
		getInitialSnapshot: async () => ({ messages: [] }),
		flushBufferedSessionEvents: async () => {},
		getAvailableModels: async () => [{ provider: "openai", id: "gpt-5", name: "GPT-5" }],
		getModelCatalog: async () => ({ models: [{ provider: "openai", id: "gpt-5", name: "GPT-5" }], configuredProviders: ["openai"] }),
		abort: async () => {
			aborted = true;
		},
		watchSession: async (targetId: string) => {
			watchedIds.push(targetId);
			return {
				subscribe: () => () => {},
				close: async () => {},
			};
		},
		dispose: async () => {},
	};
}

// ---------------------------------------------------------------------------
// [P0-1 & P2-2] Parent-PID / stdin-EOF watchdog & pack-portable.mjs launchers
// ---------------------------------------------------------------------------

test("P0-1: installParentExitWatchdog detects parent ESRCH and optional stdin EOF without affecting standalone runs", async () => {
	assert.equal(parseParentWatchdogPid({}), undefined);
	assert.equal(parseParentWatchdogPid({ PA_DESKTOP_PARENT_PID: "1" }), undefined);
	assert.equal(parseParentWatchdogPid({ PA_DESKTOP_PARENT_PID: "abc" }), undefined);
	assert.equal(parseParentWatchdogPid({ PA_DESKTOP_PARENT_PID: "4242" }), 4242);
	assert.equal(parseParentWatchdogPid({ PA_PARENT_PID: "9001" }), 9001);
	assert.equal(defaultIsPidAlive(process.pid), true);

	// 1) Parent PID transitions alive -> gone triggers exactly once.
	let alive = true;
	const reasons1: string[] = [];
	const dispose1 = installParentExitWatchdog({
		env: { PA_DESKTOP_PARENT_PID: "55555" },
		intervalMs: 50,
		isPidAlive: () => alive,
		onParentExit: (r) => reasons1.push(r),
	});
	await new Promise((r) => setTimeout(r, 80));
	assert.deepEqual(reasons1, []);
	alive = false;
	await new Promise((r) => setTimeout(r, 120));
	assert.deepEqual(reasons1, ["parent_pid_gone"]);
	dispose1();

	// 2) PA_DESKTOP_EXIT_ON_STDIN_EOF=1 triggers on stdin EOF; omitted flag ignores stdin EOF.
	const streamOptIn = new PassThrough();
	const reasons2: string[] = [];
	const dispose2 = installParentExitWatchdog({
		env: { PA_DESKTOP_EXIT_ON_STDIN_EOF: "1" },
		stdin: streamOptIn,
		onParentExit: (r) => reasons2.push(r),
	});
	streamOptIn.end();
	await new Promise((r) => setTimeout(r, 30));
	assert.deepEqual(reasons2, ["stdin_eof"]);
	dispose2();

	const streamDefault = new PassThrough();
	const reasons3: string[] = [];
	const dispose3 = installParentExitWatchdog({
		env: {},
		stdin: streamDefault,
		onParentExit: (r) => reasons3.push(r),
	});
	streamDefault.end();
	await new Promise((r) => setTimeout(r, 30));
	assert.deepEqual(reasons3, []);
	dispose3();
});

test("P0-1 & P2-2: pack-portable.mjs does not pre-spawn orphan gui-host in .vbs and never auto-exports PRIME_AGENT_KERNEL_PYTHON", () => {
	const scriptPath = join(process.cwd(), "..", "desktop", "scripts", "pack-portable.mjs");
	const source = readFileSync(scriptPath, "utf8");
	const vbsStart = source.indexOf("const vbsLines = [");
	const vbsEnd = source.indexOf("].join(\"\\r\\n\");", vbsStart);
	assert.ok(vbsStart >= 0 && vbsEnd > vbsStart, "expected vbsLines section in pack-portable.mjs");
	const vbsSection = source.slice(vbsStart, vbsEnd);

	assert.equal(
		vbsSection.includes("sh.Run \"cmd /c node"),
		false,
		"Prime Agent Desktop.vbs must not pre-spawn an unowned gui-host node process",
	);
	assert.equal(
		vbsSection.includes("WScript.Sleep"),
		false,
		"Prime Agent Desktop.vbs should not sleep waiting for an external gui-host pre-spawn",
	);
	assert.ok(
		vbsSection.includes("PRIME_AGENT_KERNEL_VENV"),
		"Prime Agent Desktop.vbs must export PRIME_AGENT_KERNEL_VENV for isolation",
	);
	assert.equal(
		vbsSection.includes("PRIME_AGENT_KERNEL_PYTHON"),
		false,
		"Prime Agent Desktop.vbs must not auto-export PRIME_AGENT_KERNEL_PYTHON (bypasses skill sync & runtime upgrades)",
	);
	assert.ok(
		source.includes(
			'set "PRIME_AGENT_KERNEL_VENV=%USERPROFILE%\\\\.local\\\\share\\\\prime-agent-desktop\\\\kernel-venv"',
		),
		"prime-agent-gui-host.cmd must set PRIME_AGENT_KERNEL_VENV",
	);
	assert.ok(
		source.includes('set "PRIME_AGENT_KERNEL_PYTHON="'),
		"prime-agent-gui-host.cmd must clear inherited PRIME_AGENT_KERNEL_PYTHON by default",
	);
	assert.ok(
		source.includes('if defined PA_KERNEL_PYTHON set "PRIME_AGENT_KERNEL_PYTHON=%PA_KERNEL_PYTHON%"'),
		"prime-agent-gui-host.cmd must honor explicit PA_KERNEL_PYTHON opt-in",
	);
	assert.equal(
		source.includes('if exist "%PRIME_AGENT_KERNEL_VENV%\\\\Scripts\\\\python.exe" set "PRIME_AGENT_KERNEL_PYTHON='),
		false,
		"prime-agent-gui-host.cmd must not auto-assign PRIME_AGENT_KERNEL_PYTHON from kernel-venv\\Scripts\\python.exe",
	);
});

// ---------------------------------------------------------------------------
// [P0-2] macOS Finder/Dock PATH augmentation
// ---------------------------------------------------------------------------

test("P0-2: augmentDarwinPath and desktopDaemonEnv augment minimal macOS Finder PATH without duplicates", () => {
	const finderPath = "/usr/bin:/bin:/usr/sbin:/sbin";
	const augmented = augmentDarwinPath(finderPath, "/Users/alice");
	assert.deepEqual(augmented.split(":"), [
		"/usr/bin",
		"/bin",
		"/usr/sbin",
		"/sbin",
		"/opt/homebrew/bin",
		"/opt/homebrew/sbin",
		"/usr/local/bin",
		"/Users/alice/.local/bin",
		"/Users/alice/.cargo/bin",
	]);

	// Preserves existing ordering and deduplicates already-present Homebrew entries.
	const macEnv = desktopDaemonEnv(
		{
			PA_DESKTOP_MODE: "1",
			PATH: "/custom/bin:/opt/homebrew/bin/:/usr/bin:/bin",
		},
		{ platform: "darwin", homeDir: "/Users/alice", uid: 501, existsFn: () => false },
	);
	const parts = (macEnv.PATH ?? "").split(":");
	assert.equal(parts[0], "/custom/bin");
	assert.equal(parts[1], "/opt/homebrew/bin");
	assert.equal(parts.filter((p) => p === "/opt/homebrew/bin").length, 1);
	assert.ok(parts.includes("/opt/homebrew/sbin"));
	assert.ok(parts.includes("/usr/local/bin"));
	assert.ok(parts.includes("/Users/alice/.local/bin"));
	assert.ok(parts.includes("/Users/alice/.cargo/bin"));

	// Windows PATH is untouched by macOS augmentation.
	const winEnv = desktopDaemonEnv(
		{ PA_DESKTOP_MODE: "1", PATH: "C:\\Windows\\System32" },
		{ platform: "win32", homeDir: "C:\\Users\\alice", existsFn: () => false },
	);
	assert.equal(winEnv.PATH, "C:\\Windows\\System32");
});

// ---------------------------------------------------------------------------
// [P0-4] daemons.connect attaches primary & re-subscribes daemon.roster
// ---------------------------------------------------------------------------

test("P0-4: daemons.connect attaches primary session and re-subscribes roster_subscribe on target daemon", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-p04-switch-"));
	await withSavedEnv(["PA_DAEMON_SOCKET", "PA_DESKTOP_PREFS_PATH", "PA_DESKTOP_AGENT_DIR"], async () => {
		const sockA = process.platform === "win32" ? "\\\\.\\pipe\\pa-test-p04-a" : join(dir, "a.sock");
		const sockB = process.platform === "win32" ? "\\\\.\\pipe\\pa-test-p04-b" : join(dir, "b.sock");
		process.env.PA_DAEMON_SOCKET = sockA;
		process.env.PA_DESKTOP_PREFS_PATH = join(dir, "prefs.json");
		delete process.env.PA_DESKTOP_AGENT_DIR;

		const clientsBySocket = new Map<string, any>();
		const makeClient = (sp: string, activeSessions: Array<Record<string, unknown>>) => {
			const requests: Array<Record<string, unknown>> = [];
			const msgListeners = new Set<(m: unknown) => void>();
			const client = {
				socketPath: sp,
				isConnected: true,
				requests,
				emitMsg(m: unknown) {
					for (const fn of msgListeners) fn(m);
				},
				connect: async () => {
					client.isConnected = true;
				},
				close: () => {
					client.isConnected = false;
				},
				waitForHello: async () => ({}),
				onClose: () => () => {},
				onMessage: (fn: (m: unknown) => void) => {
					msgListeners.add(fn);
					return () => msgListeners.delete(fn);
				},
				enableAutoReconnect: () => {},
				request: async (cmd: Record<string, unknown>) => {
					requests.push(cmd);
					if (cmd.type === "list") return { success: true, data: { sessions: activeSessions } };
					if (cmd.type === "roster_subscribe" || cmd.type === "roster_unsubscribe") {
						return { success: true, data: { ok: true } };
					}
					return { success: true, data: {} };
				},
			};
			clientsBySocket.set(sp, client);
			return client;
		};

		const clientA = makeClient(sockA, [
			{ id: "s-a1", sessionId: "s-a1", activeSessionId: "act-a1", cwd: dir, runtimeKind: "root" },
		]);
		const clientB = makeClient(sockB, [
			{ id: "s-b1", sessionId: "s-b1", activeSessionId: "act-b1", cwd: dir, runtimeKind: "root" },
			{ id: "s-b2", sessionId: "s-b2", activeSessionId: "act-b2", cwd: dir, runtimeKind: "subagent" },
		]);

		const attachedConns = new Map<string, ReturnType<typeof makeFakeConnection>>();
		const bridge = new DaemonBridge({
			createClient: (sp) => (sp === sockB ? clientB : clientA) as any,
			ensureDaemon: async () => {},
			attach: async (_client, activeSessionId) => {
				const conn = makeFakeConnection(activeSessionId, { cwd: dir });
				attachedConns.set(activeSessionId, conn);
				return conn as any;
			},
		});
		const events: Array<{ event: string; data: unknown; sessionId?: string }> = [];
		bridge.setEventSink((ev) => events.push(ev));

		// Mock read-only probe so daemons.connect sees sockB as reachable.
		(bridge as any).hub.probeSocketReadOnly = async (sp: string) => ({ socketPath: sp, sessionCount: 2 });

		// Initial connect + roster subscribe on socket A.
		await bridge.handleRequest("daemon.connect", { cwd: dir });
		await bridge.handleRequest("daemon.roster", { action: "subscribe" });
		assert.equal(clientA.requests.filter((r) => r.type === "roster_subscribe").length, 1);

		// Switch to socket B via daemons.connect.
		events.length = 0;
		const switched: any = await bridge.handleRequest("daemons.connect", { socketPath: sockB, label: "Host" });
		assert.equal(switched.connected, true);
		assert.equal(switched.activeSessionId, "act-b1");

		// Primary must be attached on socket B immediately after switch.
		assert.ok(attachedConns.has("act-b1"), "expected primary connection attached to act-b1");
		const watchRes: any = await bridge.handleRequest("session.watch", { sessionId: "act-b2" });
		assert.equal(watchRes.watching, true);
		assert.deepEqual(attachedConns.get("act-b1")!.watchedIds, ["act-b2"]);

		// models.list and agent.abort must work on primary without throwing not_connected.
		const modelsRes: any = await bridge.handleRequest("models.list", {});
		assert.ok(Array.isArray(modelsRes.models) && modelsRes.models.length > 0);
		await bridge.handleRequest("agent.abort", {});
		assert.equal(attachedConns.get("act-b1")!.aborted, true);

		// roster_subscribe must be re-sent once on clientB and deliver live roster.update events.
		assert.equal(clientB.requests.filter((r) => r.type === "roster_subscribe").length, 1);
		const preRosterEvents = events.filter((e) => e.event === "roster.update").length;
		clientB.emitMsg({ type: "event", event: { type: "roster_update", data: { changed: ["act-b2"] } } });
		assert.equal(events.filter((e) => e.event === "roster.update").length, preRosterEvents + 1);
		assert.ok(events.some((e) => e.event === "daemon.switched"));
		assert.ok(events.some((e) => e.event === "daemon.ready" && e.sessionId === "act-b1"));

		await bridge.dispose();
	});
	rmSync(dir, { recursive: true, force: true });
});

// ---------------------------------------------------------------------------
// [P1-1] list_saved_sessions missing cwd guard & no activeSessionId+sessionDir coupling
// ---------------------------------------------------------------------------

test("P1-1: DaemonSupervisor and AgentDaemon handle list_saved_sessions scope=all without cwd or activeSessionId", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-p11-saved-"));
	const sessDir = join(dir, "sessions");
	mkdirSync(sessDir, { recursive: true });
	try {
		const supervisor = new DaemonSupervisor(join(dir, "sup.sock"), {
			defaultSessionConfig: { agentDir: dir, sessionDir: sessDir, cwd: dir },
		});
		const catalogCalls: Array<{ cwd: string | undefined; sessionDir: string | undefined }> = [];
		(supervisor as any).catalog = {
			list: async (cwd: string | undefined, sessionDir: string | undefined) => {
				catalogCalls.push({ cwd, sessionDir });
				return [];
			},
		};
		const supAllRes = await (supervisor as any).handleSavedSessionList(
			{},
			{ id: "req-1", type: "list_saved_sessions", scope: "all" },
		);
		assert.equal(supAllRes.success, true);
		assert.deepEqual(catalogCalls[0], { cwd: undefined, sessionDir: undefined });

		const supDirRes = await (supervisor as any).handleSavedSessionList(
			{},
			{ id: "req-1b", type: "list_saved_sessions", scope: "all", sessionDir: sessDir },
		);
		assert.equal(supDirRes.success, true);
		assert.deepEqual(catalogCalls[1], { cwd: undefined, sessionDir: sessDir });

		const supCurrentRes = await (supervisor as any).handleSavedSessionList(
			{},
			{ id: "req-1c", type: "list_saved_sessions", scope: "current" },
		);
		assert.equal(supCurrentRes.success, true);
		assert.equal(catalogCalls[2].cwd, process.cwd());

		const daemon = new AgentDaemon(join(dir, "mode.sock"), {
			defaultSessionConfig: { agentDir: dir, sessionDir: sessDir, cwd: dir },
		});
		const modeRes = await (daemon as any).handleCommand(
			{},
			{ id: "req-2", type: "list_saved_sessions", scope: "all", sessionDir: sessDir },
			() => false,
		);
		assert.equal(modeRes.success, true);
		assert.ok(Array.isArray(modeRes.data?.sessions));

		const modeCurrentRes = await (daemon as any).handleCommand(
			{},
			{ id: "req-3", type: "list_saved_sessions", scope: "current", sessionDir: sessDir },
			() => false,
		);
		assert.equal(modeCurrentRes.success, true);
		assert.ok(Array.isArray(modeCurrentRes.data?.sessions));
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("P1-1: sessions.saved omits activeSessionId when desktop sessionDir is specified", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-p11-hub-"));
	await withSavedEnv(["PA_DAEMON_SOCKET", "PA_DESKTOP_AGENT_DIR", "PA_DESKTOP_PREFS_PATH", "PA_DESKTOP_SESSION_DIR"], async () => {
		const desktopSock = resolveDesktopDaemonSocket(process.platform, {});
		process.env.PA_DAEMON_SOCKET = desktopSock;
		process.env.PA_DESKTOP_AGENT_DIR = dir;
		process.env.PA_DESKTOP_PREFS_PATH = join(dir, "prefs.json");
		delete process.env.PA_DESKTOP_SESSION_DIR;

		const requests: Array<Record<string, unknown>> = [];
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			onClose: () => () => {},
			enableAutoReconnect: () => {},
			request: async (cmd: Record<string, unknown>) => {
				requests.push(cmd);
				if (cmd.type === "list_saved_sessions") return { success: true, data: { sessions: [] } };
				if (cmd.type === "list") return { success: true, data: { sessions: [] } };
				return { success: true, data: {} };
			},
		};
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => {},
			attach: async () => makeFakeConnection("act-stale") as any,
		});
		(bridge as any).socketPath = desktopSock;
		(bridge as any).client = fakeClient;
		(bridge as any).primary = { key: "act-stale", activeSessionId: "act-stale", active: true };

		await bridge.handleRequest("sessions.saved", { scope: "all" });
		const savedCmd = requests.find((r) => r.type === "list_saved_sessions");
		assert.ok(savedCmd);
		assert.equal(savedCmd.activeSessionId, undefined, "must not attach activeSessionId when sessionDir is set");
		assert.equal(savedCmd.sessionDir, join(dir, "sessions"));
		assert.equal(typeof savedCmd.cwd, "string");
		await bridge.dispose();
	});
	rmSync(dir, { recursive: true, force: true });
});

// ---------------------------------------------------------------------------
// [P1-2] daemon.roster survives auto-reconnect and ensureClient() replacement
// ---------------------------------------------------------------------------

test("P1-2: daemon.roster automatically re-subscribes on auto-reconnect and ensureClient() replacement, and respects unsubscribe", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-p12-roster-"));
	await withSavedEnv(["PA_DAEMON_SOCKET", "PA_DESKTOP_PREFS_PATH"], async () => {
		const sock = process.platform === "win32" ? "\\\\.\\pipe\\pa-test-p12" : join(dir, "p12.sock");
		process.env.PA_DAEMON_SOCKET = sock;
		process.env.PA_DESKTOP_PREFS_PATH = join(dir, "prefs.json");

		const createdClients: any[] = [];
		const bridge = new DaemonBridge({
			createClient: () => {
				const closeListeners = new Set<(err: Error) => void>();
				const msgListeners = new Set<(m: unknown) => void>();
				let statusCb: ((s: { status: "reconnecting" | "connected" | "failed"; error?: string }) => void) | undefined;
				const requests: Array<Record<string, unknown>> = [];
				const client = {
					isConnected: false,
					requests,
					emitClose() {
						client.isConnected = false;
						for (const fn of closeListeners) fn(new Error("closed"));
					},
					emitStatus(s: { status: "reconnecting" | "connected" | "failed"; error?: string }) {
						if (s.status === "connected") client.isConnected = true;
						statusCb?.(s);
					},
					emitMsg(m: unknown) {
						for (const fn of msgListeners) fn(m);
					},
					connect: async () => {
						client.isConnected = true;
					},
					close: () => {
						client.isConnected = false;
					},
					waitForHello: async () => ({}),
					onClose: (fn: (err: Error) => void) => {
						closeListeners.add(fn);
						return () => closeListeners.delete(fn);
					},
					onMessage: (fn: (m: unknown) => void) => {
						msgListeners.add(fn);
						return () => msgListeners.delete(fn);
					},
					enableAutoReconnect: (opts: { onStatus?: typeof statusCb }) => {
						statusCb = opts.onStatus;
					},
					request: async (cmd: Record<string, unknown>) => {
						requests.push(cmd);
						if (cmd.type === "list") return { success: true, data: { sessions: [] } };
						return { success: true, data: { ok: true } };
					},
				};
				createdClients.push(client);
				return client as any;
			},
			ensureDaemon: async () => {},
			attach: async () => makeFakeConnection("act-1") as any,
		});

		const rosterEvents: unknown[] = [];
		bridge.setEventSink((ev) => {
			if (ev.event === "roster.update") rosterEvents.push(ev.data);
		});

		await bridge.handleRequest("daemon.roster", { action: "subscribe" });
		assert.equal(createdClients.length, 1);
		const client1 = createdClients[0];
		assert.equal(client1.requests.filter((r: any) => r.type === "roster_subscribe").length, 1);

		// Auto-reconnect on same client instance.
		client1.emitClose();
		client1.emitStatus({ status: "reconnecting", error: "closed" });
		client1.emitStatus({ status: "connected" });
		await new Promise((r) => setTimeout(r, 20));
		assert.equal(client1.requests.filter((r: any) => r.type === "roster_subscribe").length, 2);
		client1.emitMsg({ type: "event", event: { type: "roster_update", data: { seq: 1 } } });
		assert.equal(rosterEvents.length, 1);

		// ensureClient() replacement when client1 is disconnected.
		client1.isConnected = false;
		await bridge.handleRequest("daemon.raw", { type: "list" });
		await new Promise((r) => setTimeout(r, 20));
		assert.equal(createdClients.length, 2);
		const client2 = createdClients[1];
		assert.equal(client2.requests.filter((r: any) => r.type === "roster_subscribe").length, 1);
		client2.emitMsg({ type: "event", event: { type: "roster_update", data: { seq: 2 } } });
		assert.equal(rosterEvents.length, 2);

		// After unsubscribe, reconnect/replacement must NOT re-subscribe.
		await bridge.handleRequest("daemon.roster", { action: "unsubscribe" });
		client2.emitClose();
		client2.emitStatus({ status: "connected" });
		await new Promise((r) => setTimeout(r, 20));
		assert.equal(client2.requests.filter((r: any) => r.type === "roster_subscribe").length, 1);

		await bridge.dispose();
	});
	rmSync(dir, { recursive: true, force: true });
});

// ---------------------------------------------------------------------------
// [P1-5] resolveTargetActiveSessionId no silent primary fallback & preserves CWD
// ---------------------------------------------------------------------------

test("P1-5: resolveTargetActiveSessionId throws session_not_found for unknown/exited targets, resolves rlmChildId, and preserves saved CWD", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-p15-target-"));
	await withSavedEnv(["PA_DAEMON_SOCKET", "PA_DESKTOP_PREFS_PATH"], async () => {
		const sock = process.platform === "win32" ? "\\\\.\\pipe\\pa-test-p15" : join(dir, "p15.sock");
		process.env.PA_DAEMON_SOCKET = sock;
		process.env.PA_DESKTOP_PREFS_PATH = join(dir, "prefs.json");

		const originalWs = join(dir, "orig-workspace");
		const callerWs = join(dir, "caller-workspace");
		const savedFile = join(dir, "saved-sub.jsonl");
		writeFileSync(
			savedFile,
			JSON.stringify({ type: "session", version: 3, id: "saved-1", cwd: originalWs }) + "\n",
			"utf8",
		);

		const createCmds: Array<Record<string, unknown>> = [];
		const msgRequests: string[] = [];
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			onClose: () => () => {},
			enableAutoReconnect: () => {},
			request: async (cmd: Record<string, unknown>) => {
				if (cmd.type === "list") {
					return {
						success: true,
						data: {
							sessions: [
								{ id: "root-1", sessionId: "root-1", activeSessionId: "act-parent", cwd: callerWs },
								{
									id: "child-1",
									sessionId: "child-1",
									activeSessionId: "act-child-1",
									rlmChildId: "sub-worker-42",
									cwd: callerWs,
								},
							],
						},
					};
				}
				if (cmd.type === "create") {
					createCmds.push(cmd);
					return {
						success: true,
						data: { activeSessionId: "act-woken-1", sessionId: "saved-1", sessionFile: savedFile, cwd: (cmd.config as any)?.cwd },
					};
				}
				if (cmd.type === "get_messages") {
					msgRequests.push(String(cmd.activeSessionId));
					return { success: true, data: { messages: [] } };
				}
				return { success: true, data: {} };
			},
		};

		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => {},
			attach: async (_c, sid) => makeFakeConnection(sid, { cwd: callerWs }) as any,
		});
		(bridge as any).primaryCwd = callerWs;
		(bridge as any).client = fakeClient;
		(bridge as any).primary = {
			key: "act-parent",
			activeSessionId: "act-parent",
			sessionId: "root-1",
			active: true,
			connection: makeFakeConnection("act-parent", { cwd: callerWs }),
		};

		// Unknown / exited subagent must NOT silently fall back to primary ("act-parent").
		for (const [method, params] of [
			["session.history", { activeSessionId: "sub-exited-999" }],
			["session.stats", { sessionId: "sub-exited-999" }],
			["agent.topology", { activeSessionId: "sub-exited-999" }],
		] as const) {
			await assert.rejects(
				() => bridge.handleRequest(method, params),
				(err: { code?: string }) => err.code === "session_not_found",
				`${method} must reject with session_not_found instead of falling back to primary`,
			);
		}
		assert.deepEqual(msgRequests, []);

		// Active subagent targeted by rlmChildId resolves to its real activeSessionId.
		const childHist: any = await bridge.handleRequest("session.history", { activeSessionId: "sub-worker-42" });
		assert.equal(childHist.activeSessionId, "act-child-1");
		assert.deepEqual(msgRequests, ["act-child-1"]);

		// Waking an inactive saved sessionPath preserves original CWD from JSONL header, never callerWs.
		const wokenHist: any = await bridge.handleRequest("session.history", { sessionPath: savedFile });
		assert.equal(wokenHist.activeSessionId, "act-woken-1");
		assert.equal(createCmds.length, 1);
		assert.equal((createCmds[0].config as any).cwd, originalWs);

		await bridge.dispose();
	});
	rmSync(dir, { recursive: true, force: true });
});

// ---------------------------------------------------------------------------
// [P1-6] sessionFilterScope (active_daemon / all_daemons / desktop_only) & zero probe spam
// ---------------------------------------------------------------------------

test("P1-6: sessions.saved honors sessionFilterScope (active_daemon, all_daemons, desktop_only) and skips daemonsList probes in single-daemon scopes", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-p16-scope-"));
	await withSavedEnv(["PA_DAEMON_SOCKET", "PA_DESKTOP_AGENT_DIR", "PA_DESKTOP_PREFS_PATH", "PA_DESKTOP_SESSION_DIR"], async () => {
		const desktopSock = resolveDesktopDaemonSocket(process.platform, {});
		const hostSock = process.platform === "win32" ? "\\\\.\\pipe\\pa-test-p16-host" : join(dir, "host.sock");
		process.env.PA_DAEMON_SOCKET = desktopSock;
		process.env.PA_DESKTOP_AGENT_DIR = dir;
		process.env.PA_DESKTOP_PREFS_PATH = join(dir, "prefs.json");
		delete process.env.PA_DESKTOP_SESSION_DIR;

		const deskFile = join(dir, "sessions", "--ws--", "desk.jsonl");
		const hostFile = join(homedir(), ".prime", "agent", "sessions", "--ws--", "host.jsonl");

		const desktopClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			onClose: () => () => {},
			enableAutoReconnect: () => {},
			request: async (cmd: Record<string, unknown>) => {
				if (cmd.type === "list_saved_sessions") {
					return {
						success: true,
						data: {
							sessions: [
								{ id: "desk-1", path: deskFile, cwd: dir, name: "Desktop S1" },
								{ id: "host-leak", path: hostFile, cwd: dir, name: "Host Leak" },
							],
						},
					};
				}
				if (cmd.type === "list") {
					return {
						success: true,
						data: {
							sessions: [
								{ id: "desk-1", sessionId: "desk-1", activeSessionId: "act-desk-1", sessionFile: deskFile, cwd: dir },
								{ id: "host-on-desk", sessionId: "host-on-desk", activeSessionId: "act-host-1", sessionFile: hostFile, cwd: dir },
							],
						},
					};
				}
				return { success: true, data: {} };
			},
		};
		const hostClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			request: async (cmd: Record<string, unknown>) => {
				if (cmd.type === "list_saved_sessions") {
					return {
						success: true,
						data: {
							sessions: [{ id: "host-1", path: hostFile, cwd: dir, name: "Host S1" }],
						},
					};
				}
				if (cmd.type === "list") {
					return { success: true, data: { sessions: [] } };
				}
				return { success: true, data: {} };
			},
		};

		const bridge = new DaemonBridge({
			createClient: () => desktopClient as any,
			ensureDaemon: async () => {},
			attach: async () => makeFakeConnection("act-desk-1") as any,
		});
		(bridge as any).socketPath = desktopSock;
		(bridge as any).client = desktopClient;

		let daemonsListCalls = 0;
		const hub = (bridge as any).hub;
		hub.daemonsList = async () => {
			daemonsListCalls++;
			return {
				activeSocket: desktopSock,
				daemons: [
					{ socketPath: desktopSock, label: "Desktop", isActive: true },
					{ socketPath: hostSock, label: "Host", isActive: false },
				],
			};
		};
		hub.createAdHocClient = () => hostClient;

		// 1) active_daemon (default): ZERO daemonsList probes, desktop-isolated sessions only.
		writeFileSync(process.env.PA_DESKTOP_PREFS_PATH, JSON.stringify({ sessionFilterScope: "active_daemon" }));
		const savedActive: any = await bridge.handleRequest("sessions.saved", { scope: "all" });
		assert.equal(daemonsListCalls, 0, "active_daemon sessions.saved must not probe all sockets via daemonsList");
		assert.deepEqual(savedActive.sessions.map((s: any) => s.id), ["desk-1"]);
		const listActive: any = await bridge.handleRequest("sessions.list", {});
		assert.deepEqual(listActive.sessions.map((s: any) => s.id), ["desk-1"]);

		// 2) all_daemons: aggregates Desktop + Host saved sessions (deduplicated) and keeps active sessions unfiltered.
		writeFileSync(process.env.PA_DESKTOP_PREFS_PATH, JSON.stringify({ sessionFilterScope: "all_daemons" }));
		const savedAll: any = await bridge.handleRequest("sessions.saved", { scope: "all" });
		assert.equal(daemonsListCalls, 1);
		assert.deepEqual(savedAll.sessions.map((s: any) => s.id).sort(), ["desk-1", "host-1"]);
		assert.ok(Array.isArray(savedAll.daemons) && savedAll.daemons.length === 2);
		const listAll: any = await bridge.handleRequest("sessions.list", {});
		assert.deepEqual(listAll.sessions.map((s: any) => s.id), ["desk-1", "host-on-desk"]);

		// 3) desktop_only (even when connected to a non-desktop socket): filters to desktop agent dir with zero probes.
		(bridge as any).socketPath = hostSock;
		writeFileSync(process.env.PA_DESKTOP_PREFS_PATH, JSON.stringify({ sessionFilterScope: "desktop_only" }));
		const savedDesktopOnly: any = await bridge.handleRequest("sessions.saved", { scope: "all" });
		assert.equal(daemonsListCalls, 1, "desktop_only must not invoke daemonsList");
		assert.deepEqual(savedDesktopOnly.sessions.map((s: any) => s.id), ["desk-1"]);

		await bridge.dispose();
	});
	rmSync(dir, { recursive: true, force: true });
});

// ---------------------------------------------------------------------------
// [P2-5 & P2-8] Windows canonicalPath, PA_DESKTOP_SESSION_DIR, and sessionOpen rlmChildId
// ---------------------------------------------------------------------------

test("P2-5 & P2-8: canonicalPath folds case on win32, PA_DESKTOP_SESSION_DIR is honored, and sessionOpen matches rlmChildId", async () => {
	// P2-5: canonicalPath case folding on win32 vs case-preserving on darwin.
	assert.equal(
		canonicalPath("C:\\Users\\Alice\\Work\\Sess.jsonl", "win32"),
		canonicalPath("c:\\users\\alice\\work\\sess.jsonl", "win32"),
	);
	assert.notEqual(
		canonicalPath("/Users/Alice/Work/Sess.jsonl", "darwin"),
		canonicalPath("/Users/alice/Work/sess.jsonl", "darwin"),
	);

	// P2-8a: PA_DESKTOP_SESSION_DIR override is honored by filterSessionsForDesktopAgentDir and desktopSessionDirForSocket.
	const dir = mkdtempSync(join(tmpdir(), "pa-p28-sessdir-"));
	const customSessDir = join(dir, "custom-sessions");
	mkdirSync(customSessDir, { recursive: true });
	await withSavedEnv(["PA_DAEMON_SOCKET", "PA_DESKTOP_AGENT_DIR", "PA_DESKTOP_SESSION_DIR", "PA_DESKTOP_PREFS_PATH"], async () => {
		const desktopSock = resolveDesktopDaemonSocket(process.platform, {});
		process.env.PA_DAEMON_SOCKET = desktopSock;
		process.env.PA_DESKTOP_AGENT_DIR = join(dir, "agent-home");
		process.env.PA_DESKTOP_SESSION_DIR = customSessDir;
		process.env.PA_DESKTOP_PREFS_PATH = join(dir, "prefs.json");

		assert.equal(desktopSessionDirForSocket(desktopSock, process.env), customSessDir);
		const customFile = join(customSessDir, "--proj--", "s1.jsonl");
		const hostFile = join(homedir(), ".prime", "agent", "sessions", "--proj--", "h1.jsonl");
		const filtered = filterSessionsForDesktopAgentDir(
			[
				{ id: "custom", path: customFile },
				{ id: "host", path: hostFile },
			],
			join(dir, "agent-home"),
		);
		assert.deepEqual(filtered.map((x) => x.id), ["custom"]);

		// P2-8b + P2-5: sessionOpen matches by rlmChildId and matches Windows case-variant sessionPath without spawning duplicate create.
		const createCalls: unknown[] = [];
		const activeFile = join(customSessDir, "CaseTest.jsonl");
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			onClose: () => () => {},
			enableAutoReconnect: () => {},
			request: async (cmd: Record<string, unknown>) => {
				if (cmd.type === "list") {
					return {
						success: true,
						data: {
							sessions: [
								{
									id: "sub-id-1",
									sessionId: "sub-id-1",
									activeSessionId: "act-sub-99",
									rlmChildId: "rlm-child-xyz",
									runtimeKind: "subagent",
									cwd: dir,
								},
								{
									id: "case-id-1",
									sessionId: "case-id-1",
									activeSessionId: "act-case-1",
									sessionFile: activeFile,
									cwd: dir,
								},
							],
						},
					};
				}
				if (cmd.type === "create") {
					createCalls.push(cmd);
					return { success: true, data: { activeSessionId: "act-dup" } };
				}
				return { success: true, data: {} };
			},
		};
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => {},
			attach: async (_c, sid) => makeFakeConnection(sid, { cwd: dir }) as any,
		});
		(bridge as any).client = fakeClient;

		const subOpened: any = await bridge.handleRequest("session.open", { sessionId: "rlm-child-xyz", setPrimary: false });
		assert.equal(subOpened.activeSessionId, "act-sub-99");

		if (process.platform === "win32") {
			const lowerVariant = activeFile.toLowerCase();
			const caseOpened: any = await bridge.handleRequest("session.open", { sessionPath: lowerVariant, setPrimary: false });
			assert.equal(caseOpened.activeSessionId, "act-case-1");
			assert.equal(createCalls.length, 0, "Windows case-variant sessionPath must match active session without calling create");
		}

		await bridge.dispose();
	});
	rmSync(dir, { recursive: true, force: true });
});
