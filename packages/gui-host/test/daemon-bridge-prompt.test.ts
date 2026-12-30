import test from "node:test";
import assert from "node:assert/strict";
import { tmpdir } from "node:os";
import { join } from "node:path";

process.env.PA_DAEMON_SOCKET = process.env.PA_DAEMON_SOCKET || (
	process.platform === "win32"
		? "\\\\.\\pipe\\pa-gui-host-unit-test-inert"
		: join(tmpdir(), "pa-gui-host-unit-test-inert.sock")
);

const { DaemonBridge, resolveStreamingBehavior } = await import("../src/daemon-bridge.ts");

function fakeConnection(activeId: string, sessionId?: string) {
	const calls: Array<{ text: string; opts: any }> = [];
	let failWith: string | undefined;
	return {
		calls,
		setFailure(msg?: string) { failWith = msg; },
		conn: {
			subscribe: () => () => {},
			getState: async () => ({ activeSessionId: activeId, sessionId }),
			getInitialSnapshot: async () => ({}),
			prompt: async (text: string, opts: any) => {
				if (failWith) throw new Error(failWith);
				calls.push({ text, opts });
			},
		},
	};
}

async function makeBridge(primaryId = "act-root", primarySessionId = "sess-root") {
	const primaryFake = fakeConnection(primaryId, primarySessionId);
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => {
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{ id: primaryId, activeSessionId: primaryId, sessionId: primarySessionId, cwd: "C:/work" },
							{ id: "act-child-1", activeSessionId: "act-child-1", sessionId: "sub-child-1", cwd: "C:/work" },
						],
					},
				};
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};
	const childConn = fakeConnection("act-child-1", "sub-child-1");
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async (_c: any, activeId: string) => {
			if (activeId === "act-child-1") return childConn.conn as any;
			throw new Error(`unexpected attach: ${activeId}`);
		},
	});
	const b = bridge as any;
	b.primary = {
		key: primaryId,
		connection: primaryFake.conn,
		unsubscribe: () => {},
		active: true,
		subscriptionId: 1,
		seenEventSequences: new Set(),
		activeSessionId: primaryId,
		sessionId: primarySessionId,
	};
	b.sessions.set(primaryId, b.primary);
	b.indexSessionEntryAliases(b.primary);
	return { bridge, b, primaryFake, childConn };
}

test("resolveStreamingBehavior defaults to steer and honors mode aliases", () => {
	assert.equal(resolveStreamingBehavior({}), "steer");
	assert.equal(resolveStreamingBehavior({ streamingBehavior: "followUp" }), "followUp");
	assert.equal(resolveStreamingBehavior({ streamingBehavior: "steer" }), "steer");
	assert.equal(resolveStreamingBehavior({ mode: "followUp" }), "followUp");
	assert.equal(resolveStreamingBehavior({ mode: "queue" }), "followUp");
});

test("prompt.send passes streamingBehavior steer by default and followUp when requested", async () => {
	const { bridge, primaryFake } = await makeBridge();
	const res1 = await bridge.handleRequest("prompt.send", { text: "interrupt now", sessionId: "act-root" }) as any;
	assert.equal(res1.sent, true);
	assert.equal(primaryFake.calls.length, 1);
	assert.equal(primaryFake.calls[0].opts.streamingBehavior, "steer");
	assert.equal(primaryFake.calls[0].opts.queueIfBusy, true);

	await bridge.handleRequest("prompt.send", { text: "run after", sessionId: "act-root", streamingBehavior: "followUp" });
	assert.equal(primaryFake.calls[1].opts.streamingBehavior, "followUp");

	await bridge.handleRequest("session.prompt", { message: "via session.prompt alias" });
	assert.equal(primaryFake.calls[2].text, "via session.prompt alias");
	assert.equal(primaryFake.calls[2].opts.streamingBehavior, "steer");

	await bridge.handleRequest("prompt", { text: "via prompt alias", mode: "queue" });
	assert.equal(primaryFake.calls[3].opts.streamingBehavior, "followUp");
});

test("subagent activeSessionId, persistent sessionId and sub- id resolve to child entry, not primary", async () => {
	const { bridge, b, primaryFake, childConn } = await makeBridge();

	const fakeChildEntry = {
		key: "act-child-1",
		connection: childConn.conn,
		unsubscribe: () => {},
		active: true,
		subscriptionId: 1,
		seenEventSequences: new Set(),
		activeSessionId: "act-child-1",
		sessionId: "sub-child-1",
	};
	b.sessions.set("act-child-1", fakeChildEntry);
	b.indexSessionEntryAliases(fakeChildEntry);
	b.sessionAliases.set("sub-subagent-xyz", fakeChildEntry);

	await bridge.handleRequest("prompt.send", { text: "to sub- id", sessionId: "sub-subagent-xyz", streamingBehavior: "followUp" });
	await bridge.handleRequest("prompt.send", { text: "to persistent id", sessionId: "sub-child-1" });
	await bridge.handleRequest("prompt.send", { text: "to active id", activeSessionId: "act-child-1" });

	assert.equal(primaryFake.calls.length, 0, "child prompts must never fall back to primary session");
	assert.equal(childConn.calls.length, 3);
	assert.equal(childConn.calls[0].opts.streamingBehavior, "followUp");
	assert.equal(childConn.calls[1].opts.streamingBehavior, "steer");
	assert.equal(childConn.calls[2].text, "to active id");
});

test("prompt.send attaches unknown child sessionId on demand from daemon list", async () => {
	const { bridge, childConn } = await makeBridge();
	const res = await bridge.handleRequest("prompt.send", {
		text: "hello child",
		sessionId: "act-child-1",
	}) as any;
	assert.equal(res.sent, true);
	assert.equal(res.activeSessionId, "act-child-1");
	assert.equal(childConn.calls.length, 1);
	assert.equal(childConn.calls[0].opts.streamingBehavior, "steer");
});

test("daemon.raw prompt passes streamingBehavior and queueIfBusy", async () => {
	const { bridge, b } = await makeBridge();
	const sent: any[] = [];
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => { sent.push(cmd); return { success: true, data: { ok: true } }; },
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};
	b.client = fakeClient;
	b.daemonReady = true;
	await bridge.handleRequest("daemon.raw", { type: "prompt", message: "raw prompt", sessionId: "act-root" });
	const promptCmd = sent.find((c) => c.type === "prompt");
	assert.ok(promptCmd);
	assert.equal(promptCmd.streamingBehavior, "steer");
	assert.equal(promptCmd.queueIfBusy, true);
});

test("rejected prompt.send surfaces error instead of silently dropping", async () => {
	const { bridge, primaryFake } = await makeBridge();
	primaryFake.setFailure("Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.");
	await assert.rejects(
		() => bridge.handleRequest("prompt.send", { text: "should fail" }),
		/already processing/,
	);
});
