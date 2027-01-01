import assert from "node:assert/strict";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

process.env.PA_DAEMON_SOCKET =
	process.env.PA_DAEMON_SOCKET ||
	(process.platform === "win32"
		? "\\\\.\\pipe\\pa-gui-host-stats-test-inert"
		: join(tmpdir(), "pa-gui-host-stats-test-inert.sock"));

const { DaemonBridge } = await import("../src/daemon-bridge.ts");

function makeStatsBridge(opts: {
	statsContextUsage?: Record<string, unknown> | null;
	stateContextUsage?: Record<string, unknown> | null;
}) {
	const primaryConn = {
		subscribe: () => () => {},
		getState: async () => ({
			activeSessionId: "act-1",
			sessionId: "sess-1",
			isStreaming: false,
			...(opts.stateContextUsage !== undefined ? { contextUsage: opts.stateContextUsage } : {}),
		}),
		getInitialSnapshot: async () => ({}),
	};

	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: Record<string, unknown>) => {
			if (cmd.type === "get_session_stats") {
				return {
					success: true,
					data: {
						tokens: { input: 500_000, output: 100_000, cacheRead: 0, cacheWrite: 0, total: 600_000 },
						cost: 1.23,
						...(opts.statsContextUsage !== undefined ? { contextUsage: opts.statsContextUsage } : {}),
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
		key: "act-1",
		connection: primaryConn,
		unsubscribe: () => {},
		active: true,
		subscriptionId: 1,
		activeSessionId: "act-1",
		sessionId: "sess-1",
		cwd: "/tmp/w",
	};
	b.sessions.set("act-1", b.primary);
	return bridge;
}

test("session.stats prefers live get_session_stats contextUsage over stale cached getState()", async () => {
	const bridge = makeStatsBridge({
		statsContextUsage: { tokens: 72_400, contextWindow: 512_000, percent: 14.14 },
		stateContextUsage: { tokens: 138_311, contextWindow: 512_000, percent: 27.01 },
	});
	const res = (await bridge.handleRequest("session.stats", { sessionId: "act-1" })) as any;
	assert.equal(res.contextTokens, 72_400);
	assert.equal(res.contextWindow, 512_000);
	assert.equal(res.contextPercent, 14.14);
	assert.deepEqual(res.contextUsage, { tokens: 72_400, contextWindow: 512_000, percent: 14.14 });
});

test("session.stats preserves post-compaction null from live get_session_stats instead of resurrecting stale getState()", async () => {
	const bridge = makeStatsBridge({
		statsContextUsage: { tokens: null, contextWindow: 512_000, percent: null },
		stateContextUsage: { tokens: 138_311, contextWindow: 512_000, percent: 27.01 },
	});
	const res = (await bridge.handleRequest("session.stats", { sessionId: "act-1" })) as any;
	assert.equal(res.contextTokens, null);
	assert.equal(res.contextWindow, 512_000);
	assert.equal(res.contextPercent, null);
	assert.deepEqual(res.contextUsage, { tokens: null, contextWindow: 512_000, percent: null });
});

test("session.stats falls back to getState() contextUsage when legacy get_session_stats omits it", async () => {
	const bridge = makeStatsBridge({
		statsContextUsage: undefined,
		stateContextUsage: { tokens: 64_000, contextWindow: 200_000, percent: 32 },
	});
	const res = (await bridge.handleRequest("session.stats", { sessionId: "act-1" })) as any;
	assert.equal(res.contextTokens, 64_000);
	assert.equal(res.contextWindow, 200_000);
	assert.equal(res.contextPercent, 32);
});

test("session.stats treats explicit null contextUsage from live get_session_stats as authoritative instead of falling back to getState()", async () => {
	const bridge = makeStatsBridge({
		statsContextUsage: null,
		stateContextUsage: { tokens: 138_311, contextWindow: 512_000, percent: 27.01 },
	});
	const res = (await bridge.handleRequest("session.stats", { sessionId: "act-1" })) as any;
	assert.equal(res.contextTokens, null);
	assert.equal(res.contextWindow, 512_000);
	assert.equal(res.contextPercent, null);
	assert.deepEqual(res.contextUsage, { tokens: null, contextWindow: 512_000, percent: null });
});
