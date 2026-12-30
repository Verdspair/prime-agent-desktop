import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { DaemonBridge } from "../src/daemon-bridge.ts";

test("sessionOpen preserves original workspace cwd from session header, never caller primaryCwd", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-ws-open-"));
	const prevSocket = process.env.PA_DAEMON_SOCKET;
	const prevPrefs = process.env.PA_DESKTOP_PREFS_PATH;
	process.env.PA_DAEMON_SOCKET = process.platform === "win32"
		? "\\\\.\\pipe\\pa-ws-open-unit-test-inert"
		: join(dir, "inert.sock");
	process.env.PA_DESKTOP_PREFS_PATH = join(dir, "gui-desktop-prefs.json");
	try {
		const otherWs = join(dir, "project-alpha");
		const currentWs = join(dir, "project-beta");
		const sessPath = join(dir, "alpha-session.jsonl");
		writeFileSync(sessPath, JSON.stringify({ type: "session", version: 3, id: "psid-alpha", cwd: otherWs }) + "\n", "utf8");

		const createCalls: Array<Record<string, any>> = [];
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			request: async (cmd: any) => {
				if (cmd.type === "list") {
					return { success: true, data: [] }; // no active summaries -> triggers create
				}
				if (cmd.type === "create") {
					createCalls.push(cmd);
					return {
						success: true,
						data: {
							id: "act-alpha-1",
							activeSessionId: "act-alpha-1",
							sessionId: "psid-alpha",
							sessionFile: sessPath,
							cwd: cmd.config?.cwd ?? currentWs,
						},
					};
				}
				return { success: true, data: {} };
			},
			onMessage: () => () => {},
			onClose: () => () => {},
		};
		const fakeConnection = {
			activeSessionId: "act-alpha-1",
			sessionId: "psid-alpha",
			connect: async () => {},
			getState: async () => ({ activeSessionId: "act-alpha-1", sessionId: "psid-alpha", cwd: createCalls[0]?.config?.cwd }),
			setEventSink: () => {},
			subscribe: async () => {},
			messages: async () => [],
			stats: async () => ({}),
		};
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => ({}),
			attach: async () => fakeConnection as any,
		});
		(bridge as any).primaryCwd = currentWs;
		(bridge as any).primary = { key: "cur-primary", activeSessionId: "act-beta", sessionId: "psid-beta" };
		(bridge as any).initialSync = async () => {};
		(bridge as any).closeWatchersForSession = () => {};

		const out: any = await bridge.handleRequest("session.open", { sessionPath: sessPath, setPrimary: true });
		assert.ok(out);
		assert.equal(createCalls.length, 1);
		assert.equal(createCalls[0].config.cwd, otherWs, "sessionOpen must send original session cwd, not caller primaryCwd");
	} finally {
		if (prevSocket === undefined) delete process.env.PA_DAEMON_SOCKET; else process.env.PA_DAEMON_SOCKET = prevSocket;
		if (prevPrefs === undefined) delete process.env.PA_DESKTOP_PREFS_PATH; else process.env.PA_DESKTOP_PREFS_PATH = prevPrefs;
		rmSync(dir, { recursive: true, force: true });
	}
});
