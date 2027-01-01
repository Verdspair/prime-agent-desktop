import assert from "node:assert/strict";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

process.env.PA_DAEMON_SOCKET =
	process.env.PA_DAEMON_SOCKET ||
	(process.platform === "win32"
		? "\\\\.\\pipe\\pa-gui-host-rename-test-inert"
		: join(tmpdir(), "pa-gui-host-rename-test-inert.sock"));

const { DaemonBridge } = await import("../src/daemon-bridge.ts");

function makeRenameBridge() {
	const primaryCalls: Array<{ fn: string; args: unknown[] }> = [];
	const daemonRequests: Array<Record<string, unknown>> = [];

	const primaryConn = {
		subscribe: () => () => {},
		getState: async () => ({ activeSessionId: "act-a", sessionId: "sess-a" }),
		getInitialSnapshot: async () => ({}),
		setSessionName: async (name: string) => {
			primaryCalls.push({ fn: "setSessionName", args: [name] });
		},
		renameSavedSession: async (sessionPath: string, name: string) => {
			primaryCalls.push({ fn: "renameSavedSession", args: [sessionPath, name] });
		},
	};

	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: Record<string, unknown>) => {
			daemonRequests.push(cmd);
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{ id: "act-a", activeSessionId: "act-a", sessionId: "sess-a", cwd: "/tmp/w" },
							{ id: "act-b", activeSessionId: "act-b", sessionId: "sess-b", cwd: "/tmp/w" },
						],
					},
				};
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};

	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.primary = {
		key: "act-a",
		connection: primaryConn,
		unsubscribe: () => {},
		active: true,
		subscriptionId: 1,
		activeSessionId: "act-a",
		sessionId: "sess-a",
		sessionFile: "/tmp/a.jsonl",
		cwd: "/tmp/w",
	};
	b.sessions.set("act-a", b.primary);
	return { bridge, primaryCalls, daemonRequests };
}

test("session.rename routes unattached active sessionId via set_session_name without session_not_found", async () => {
	const { bridge, primaryCalls, daemonRequests } = makeRenameBridge();
	const res = await bridge.handleRequest("session.rename", { sessionId: "act-b", name: "Renamed B" });
	assert.deepEqual(res, { renamed: true, sessionId: "act-b", name: "Renamed B" });
	assert.equal(primaryCalls.length, 0);
	const setCmd = daemonRequests.find((r) => r.type === "set_session_name");
	assert.deepEqual(setCmd, { type: "set_session_name", activeSessionId: "act-b", name: "Renamed B" });
});

test("session.rename with sessionPath never stamps primary.activeSessionId onto rename_saved_session", async () => {
	const { bridge, primaryCalls, daemonRequests } = makeRenameBridge();
	const res = await bridge.handleRequest("session.rename", { sessionPath: "/tmp/b.jsonl", name: "Saved B" });
	assert.deepEqual(res, { renamed: true, sessionPath: "/tmp/b.jsonl", name: "Saved B" });
	assert.equal(primaryCalls.length, 0, "must not route through primary.connection.renameSavedSession");
	const renameCmd = daemonRequests.find((r) => r.type === "rename_saved_session");
	assert.deepEqual(renameCmd, { type: "rename_saved_session", sessionPath: "/tmp/b.jsonl", name: "Saved B" });
	assert.equal("activeSessionId" in (renameCmd ?? {}), false);
});

test("session.rename with offline persistent sessionId plus sessionPath falls back cleanly to rename_saved_session", async () => {
	const { bridge, primaryCalls, daemonRequests } = makeRenameBridge();
	const res = await bridge.handleRequest("session.rename", {
		sessionId: "sess-offline-uuid",
		sessionPath: "/tmp/offline.jsonl",
		name: "Offline Renamed",
	});
	assert.deepEqual(res, { renamed: true, sessionPath: "/tmp/offline.jsonl", name: "Offline Renamed" });
	assert.equal(primaryCalls.length, 0);
	const renameCmd = daemonRequests.find((r) => r.type === "rename_saved_session");
	assert.deepEqual(renameCmd, {
		type: "rename_saved_session",
		sessionPath: "/tmp/offline.jsonl",
		name: "Offline Renamed",
	});
});

test("session.rename falls back to rename_saved_session when stale active sessionId is gone, but propagates real errors", async () => {
	const daemonRequests: Array<Record<string, unknown>> = [];
	let setSessionError = "Unknown active session: act-closed";
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: Record<string, unknown>) => {
			daemonRequests.push(cmd);
			if (cmd.type === "set_session_name") {
				return { success: false, error: setSessionError };
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};

	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
	});
	const b = bridge as any;
	b.client = fakeClient;
	// Simulate closed primary still retained as inactive entry plus cached summary
	const closedEntry = {
		key: "act-closed",
		connection: {},
		unsubscribe: () => {},
		active: false,
		subscriptionId: 0,
		activeSessionId: "act-closed",
		sessionId: "sess-closed",
		sessionFile: "/tmp/closed.jsonl",
		cwd: "/tmp/w",
	};
	b.primary = closedEntry;
	b.sessions.set("act-closed", closedEntry);
	b.lastActiveSummaries = [
		{ id: "act-closed", activeSessionId: "act-closed", sessionId: "sess-closed", cwd: "/tmp/w" },
	];

	const res = await bridge.handleRequest("session.rename", {
		sessionId: "sess-closed",
		sessionPath: "/tmp/closed.jsonl",
		name: "Closed Renamed",
	});
	assert.deepEqual(res, { renamed: true, sessionPath: "/tmp/closed.jsonl", name: "Closed Renamed" });
	assert.deepEqual(
		daemonRequests.map((r) => r.type),
		["set_session_name", "rename_saved_session"],
	);
	assert.deepEqual(daemonRequests[1], {
		type: "rename_saved_session",
		sessionPath: "/tmp/closed.jsonl",
		name: "Closed Renamed",
	});

	// Real collision error must NOT silently fall back to rename_saved_session.
	daemonRequests.length = 0;
	setSessionError = "an agent of that name already exists";
	await assert.rejects(
		bridge.handleRequest("session.rename", {
			sessionId: "sess-closed",
			sessionPath: "/tmp/closed.jsonl",
			name: "Duplicate",
		}),
		/already exists/,
	);
	assert.deepEqual(
		daemonRequests.map((r) => r.type),
		["set_session_name"],
	);
});
