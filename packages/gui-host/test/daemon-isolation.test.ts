import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { homedir } from "node:os";
import { join } from "node:path";

const savedEnv = {
	PA_DAEMON_SOCKET: process.env.PA_DAEMON_SOCKET,
	PA_DESKTOP_MODE: process.env.PA_DESKTOP_MODE,
	PA_DESKTOP_AGENT_DIR: process.env.PA_DESKTOP_AGENT_DIR,
};
process.env.PA_DAEMON_SOCKET = process.platform === "win32"
	? "\\\\.\\pipe\\pa-gui-host-isolation-test-inert"
	: join(tmpdir(), "pa-gui-host-isolation-test-inert.sock");
delete process.env.PA_DESKTOP_MODE;
delete process.env.PA_DESKTOP_AGENT_DIR;

const {
	desktopAgentDirForSocket,
	desktopDaemonEnv,
	filterSessionsForDesktopAgentDir,
	prepareDesktopAgentHome,
	resolveDesktopAgentDir,
	resolveDesktopSessionDir,
} = await import("../src/daemon-isolation.ts");
const { resolveDesktopDaemonSocket, resolveDesktopHomeDir } = await import("../src/desktop-paths.ts");
const { DaemonBridge } = await import("../src/daemon-bridge.ts");

function restoreEnv() {
	for (const [k, v] of Object.entries(savedEnv)) {
		if (v === undefined) delete process.env[k];
		else process.env[k] = v;
	}
}

test("resolveDesktopAgentDir honors explicit override, desktop socket, desktop mode, and non-desktop fallback", () => {
	const homeDefault = join(resolveDesktopHomeDir(process.platform, {}), "agent-home");
	const desktopSock = resolveDesktopDaemonSocket(process.platform, {});
	const hostSock = process.platform === "win32" ? "\\\\.\\pipe\\prime-agent-daemon" : "/tmp/prime-agent-1000/daemon.sock";
	assert.equal(resolveDesktopAgentDir({}), "");
	assert.equal(resolveDesktopAgentDir({ PA_DAEMON_SOCKET: hostSock }), "");
	const custom = join(tmpdir(), "custom-desktop-agent");
	assert.equal(resolveDesktopAgentDir({ PA_DESKTOP_AGENT_DIR: custom, PA_DAEMON_SOCKET: hostSock }), custom);
	assert.equal(resolveDesktopAgentDir({ PA_DAEMON_SOCKET: desktopSock }), homeDefault);
	assert.equal(resolveDesktopAgentDir({ PA_DAEMON_SOCKET: "\\\\.\\pipe\\PRIME-AGENT-DESKTOP-x" }), homeDefault);
	assert.equal(resolveDesktopAgentDir({ PA_DESKTOP_MODE: "1" }), homeDefault);
});

test("desktopDaemonEnv injects agentDir/sessionDir vars without mutating baseEnv and is a no-op outside desktop mode", () => {
	const desktopSock = resolveDesktopDaemonSocket(process.platform, {});
	const hostSock = process.platform === "win32" ? "\\\\.\\pipe\\prime-agent-daemon" : "/tmp/prime-agent-1000/daemon.sock";
	const base: NodeJS.ProcessEnv = { PA_DAEMON_SOCKET: desktopSock, KEEP_ME: "1" };
	const out = desktopDaemonEnv(base);
	const expectedHome = resolveDesktopHomeDir(process.platform, {});
	const expectedDir = join(expectedHome, "agent-home");
	assert.equal(out.PRIME_AGENT_CODING_AGENT_DIR, expectedDir);
	assert.equal(out.PRIME_AGENT_SESSION_DIR, join(expectedDir, "sessions"));
	assert.equal(out.PA_DESKTOP_AGENT_DIR, expectedDir);
	assert.equal(out.PRIME_AGENT_KERNEL_VENV, join(expectedHome, "kernel-venv"));
	assert.equal(out.KEEP_ME, "1");
	assert.equal(base.PRIME_AGENT_CODING_AGENT_DIR, undefined);

	const nonDesktop = desktopDaemonEnv({ PA_DAEMON_SOCKET: hostSock, PRIME_AGENT_CODING_AGENT_DIR: "host" });
	assert.equal(nonDesktop.PRIME_AGENT_CODING_AGENT_DIR, "host");
	assert.equal(resolveDesktopSessionDir({ PA_DAEMON_SOCKET: hostSock }), "");
});

test("desktopAgentDirForSocket resolves only desktop sockets", () => {
	const expectedDir = join(resolveDesktopHomeDir(process.platform, {}), "agent-home");
	const desktopSock = resolveDesktopDaemonSocket(process.platform, {});
	const hostSock = process.platform === "win32" ? "\\\\.\\pipe\\prime-agent-daemon" : "/tmp/prime-agent-1000/daemon.sock";
	assert.equal(desktopAgentDirForSocket(desktopSock, {}), expectedDir);
	assert.equal(desktopAgentDirForSocket(hostSock, {}), "");
});

test("prepareDesktopAgentHome seeds config templates but never copies sessions", () => {
	const root = mkdtempSync(join(tmpdir(), "pa-desktop-iso-"));
	try {
		const agentDir = join(root, "agent-home");
		const hostDir = join(root, "host-agent");
		mkdirSync(join(hostDir, "sessions"), { recursive: true });
		writeFileSync(join(hostDir, "models.json"), '{"providers":{}}\n');
		writeFileSync(join(hostDir, "auth.json"), '{"openai":"key"}\n');
		writeFileSync(join(hostDir, "settings.json"), JSON.stringify({ sessionDir: join(hostDir, "sessions"), theme: "dark" }) + "\n");
		writeFileSync(join(hostDir, "sessions", "host.jsonl"), '{"host":true}\n');

		const env = { PA_DESKTOP_AGENT_DIR: agentDir };
		const created = prepareDesktopAgentHome(env, hostDir);
		assert.equal(created, agentDir);
		assert.equal(existsSync(join(agentDir, "sessions")), true);
		assert.equal(existsSync(join(agentDir, "sessions", "host.jsonl")), false);
		assert.equal(existsSync(join(agentDir, "models.json")), true);
		assert.equal(existsSync(join(agentDir, "auth.json")), true);
		const seededSettings = JSON.parse(readFileSync(join(agentDir, "settings.json"), "utf8"));
		assert.equal(seededSettings.sessionDir, undefined);
		assert.equal(seededSettings.theme, "dark");

		// Existing desktop config is never overwritten on subsequent calls
		writeFileSync(join(agentDir, "models.json"), '{"custom":true}\n');
		prepareDesktopAgentHome(env, hostDir);
		assert.equal(JSON.parse(readFileSync(join(agentDir, "models.json"), "utf8")).custom, true);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});

test("filterSessionsForDesktopAgentDir keeps desktop sessions and subagent session-artifacts, blocks host and config paths", () => {
	const agentDir = join(tmpdir(), "pa-filter-desktop-agent");
	const hostFile = join(homedir(), ".prime", "agent", "sessions", "--user--", "host.jsonl");
	const hostSubagentFile = join(homedir(), ".prime", "agent", "session-artifacts", "root-host", "sub-1111", "child.jsonl");
	const inFile1 = join(agentDir, "sessions", "--work--", "s1.jsonl");
	const inFile2 = join(agentDir, "sessions", "--other--", "s2.jsonl");
	const subagentFile = join(agentDir, "session-artifacts", "root-1", "sub-2c2b36ff", "child-1.jsonl");
	const nestedSubagentFile = join(agentDir, "session-artifacts", "root-1", "sub-2c2b36ff", "sub-depth2", "child-2.jsonl");
	const siblingTrapFile = join(agentDir, "session-artifacts2", "root-1", "sub-fake", "evil.jsonl");
	const configFile = join(agentDir, "settings.json");
	const items = [
		{ id: "host-1", sessionFile: hostFile, path: hostFile, isActive: false },
		{ id: "host-active-not-kept", sessionFile: hostFile, isActive: true, activeSessionId: "act-host" },
		{ id: "host-subagent", sessionFile: hostSubagentFile, runtimeKind: "subagent", isActive: true },
		{ id: "iso-1", sessionFile: inFile1 },
		{ id: "iso-2", path: inFile2 },
		{ id: "iso-sub-1", sessionFile: subagentFile, runtimeKind: "subagent", parentActiveSessionId: "act-root" },
		{ id: "iso-sub-2", sessionFile: nestedSubagentFile, runtimeKind: "subagent", rlmDepth: 2 },
		{ id: "sibling-trap", sessionFile: siblingTrapFile },
		{ id: "config-file", sessionFile: configFile },
		{ id: "runtime-only", activeSessionId: "act-runtime" },
		{ id: "no-file-inactive" },
		{ id: "kept-host", sessionFile: hostFile },
	];
	const keep = new Set(["kept-host"]);
	const filtered = filterSessionsForDesktopAgentDir(items, agentDir, keep);
	const ids = filtered.map((i) => i.id);
	// Desktop sessions + desktop session-artifacts subagents + no-file runtimes + keepKeys are kept;
	// host sessions, host subagents, sibling prefix traps, and config files are dropped.
	assert.deepEqual(ids, ["iso-1", "iso-2", "iso-sub-1", "iso-sub-2", "runtime-only", "no-file-inactive", "kept-host"]);
	// Non-mutation and non-empty agentDir guard
	assert.equal(items.length, 12);
	assert.equal(filterSessionsForDesktopAgentDir(items, ""), items);
});

test("DaemonBridge.savedSessions / sessionsList use only the current socket in active_daemon scope and filter host sessions", async () => {
	const agentDir = mkdtempSync(join(tmpdir(), "pa-daemon-bridge-iso-"));
	const desktopSock = resolveDesktopDaemonSocket(process.platform, {});
	process.env.PA_DAEMON_SOCKET = desktopSock;
	process.env.PA_DESKTOP_AGENT_DIR = agentDir;
	process.env.PA_DESKTOP_PREFS_PATH = join(agentDir, "prefs.json");
	writeFileSync(process.env.PA_DESKTOP_PREFS_PATH, JSON.stringify({ sessionFilterScope: "active_daemon" }));

	const hostFile = join(homedir(), ".prime", "agent", "sessions", "--user--", "host.jsonl");
	const hostSubFile = join(homedir(), ".prime", "agent", "session-artifacts", "host-1", "sub-host", "child.jsonl");
	const isoFile = join(agentDir, "sessions", "--work--", "iso.jsonl");
	const isoSubFile = join(agentDir, "session-artifacts", "iso-1", "sub-abc12345", "child-iso.jsonl");
	const fakeWork = join(agentDir, "work");
	const requests: any[] = [];
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		onClose: () => () => {},
		enableAutoReconnect: () => {},
		request: async (cmd: any) => {
			requests.push(cmd);
			if (cmd.type === "list_saved_sessions") {
				return {
					success: true,
					data: {
						sessions: [
							{ id: "host-1", path: hostFile, cwd: fakeWork, name: "Host old" },
							{ id: "iso-1", path: isoFile, cwd: fakeWork, name: "Desktop session" },
							{ id: "runtime-1", name: "Runtime without file" },
						],
					},
				};
			}
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{ id: "iso-1", sessionId: "iso-1", activeSessionId: "act-iso", sessionFile: isoFile, cwd: fakeWork },
							{ id: "iso-sub", sessionId: "child-iso", activeSessionId: "act-iso-sub", parentActiveSessionId: "act-iso", runtimeKind: "subagent", rlmDepth: 1, rlmChildId: "sub-abc12345", sessionName: "researcher", sessionFile: isoSubFile, cwd: fakeWork },
							{ id: "host-active", sessionId: "host-active", activeSessionId: "act-host", sessionFile: hostFile, cwd: fakeWork },
							{ id: "host-sub", sessionId: "child-host", activeSessionId: "act-host-sub", runtimeKind: "subagent", sessionFile: hostSubFile, cwd: fakeWork },
						],
					},
				};
			}
			return { success: true, data: {} };
		},
	};

	try {
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => {},
			attach: async () => { throw new Error("not needed"); },
		});
		(bridge as any).socketPath = desktopSock;
		(bridge as any).client = fakeClient;
		(bridge as any).daemonReady = true;

		const saved: any = await bridge.handleRequest("sessions.saved", { scope: "all" });
		const savedIds = saved.sessions.map((s: any) => s.id);
		assert.deepEqual(savedIds, ["iso-1", "runtime-1"]);
		const listReq = requests.find((r) => r.type === "list_saved_sessions");
		assert.equal(listReq.scope, "all");
		assert.equal(listReq.sessionDir, join(agentDir, "sessions"));

		const activeList: any = await bridge.handleRequest("sessions.list", {});
		// Desktop root + desktop subagent under session-artifacts are kept; host sessions & host subagents are filtered out.
		assert.deepEqual(activeList.sessions.map((s: any) => s.id), ["iso-1", "iso-sub"]);
		assert.equal(activeList.sessions[1].rlmChildId, "sub-abc12345");
		assert.equal(activeList.sessions[1].parentActiveSessionId, "act-iso");
	} finally {
		restoreEnv();
		delete process.env.PA_DESKTOP_PREFS_PATH;
		rmSync(agentDir, { recursive: true, force: true });
	}
});
