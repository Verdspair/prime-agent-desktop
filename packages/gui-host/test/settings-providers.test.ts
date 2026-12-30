import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, readFile, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

process.env.PA_DAEMON_SOCKET = process.platform === "win32"
	? "\\\\.\\pipe\\pa-gui-host-unit-test-inert"
	: join(tmpdir(), "pa-gui-host-unit-test-inert.sock");
delete process.env.PA_DESKTOP_AGENT_DIR;

const { DaemonBridge } = await import("../src/daemon-bridge.ts");
const { resolveDesktopAgentDir, resolveDesktopDaemonSocket, resolveDesktopSessionDir } = await import("../src/desktop-paths.ts");

async function makeTempBridge() {
	const dir = await mkdtemp(join(tmpdir(), "pa-desktop-settings-"));
	const prevAgentDir = process.env.PA_DESKTOP_AGENT_DIR;
	const prevSocket = process.env.PA_DAEMON_SOCKET;
	process.env.PA_DESKTOP_AGENT_DIR = dir;
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: { type: string }) => ({ success: true, data: cmd.type === "get_connection_state" ? { thinkingLevel: "high" } : {} }),
		onClose: () => () => {},
	};
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => { throw new Error("unused"); },
	});
	(bridge as any).client = fakeClient;
	(bridge as any).clientSocketPath = (bridge as any).socketPath;
	return {
		dir,
		bridge,
		async cleanup() {
			if (prevAgentDir === undefined) delete process.env.PA_DESKTOP_AGENT_DIR;
			else process.env.PA_DESKTOP_AGENT_DIR = prevAgentDir;
			if (prevSocket === undefined) delete process.env.PA_DAEMON_SOCKET;
			else process.env.PA_DAEMON_SOCKET = prevSocket;
			await rm(dir, { recursive: true, force: true });
		},
	};
}

test("desktop-paths resolution rules", () => {
	const prev = {
		dir: process.env.PA_DESKTOP_AGENT_DIR,
		socket: process.env.PA_DAEMON_SOCKET,
		mode: process.env.PA_DESKTOP_MODE,
	};
	try {
		delete process.env.PA_DESKTOP_AGENT_DIR;
		process.env.PA_DAEMON_SOCKET = resolveDesktopDaemonSocket();
		process.env.PA_DESKTOP_MODE = "1";
		assert.ok(resolveDesktopAgentDir().includes("prime-agent-desktop"));
		assert.ok(resolveDesktopSessionDir().includes("sessions"));
		const customAgentHome = join(tmpdir(), "custom-agent-home");
		process.env.PA_DESKTOP_AGENT_DIR = customAgentHome;
		assert.equal(resolveDesktopAgentDir(), customAgentHome);
	} finally {
		if (prev.dir === undefined) delete process.env.PA_DESKTOP_AGENT_DIR; else process.env.PA_DESKTOP_AGENT_DIR = prev.dir;
		if (prev.socket === undefined) delete process.env.PA_DAEMON_SOCKET; else process.env.PA_DAEMON_SOCKET = prev.socket;
		if (prev.mode === undefined) delete process.env.PA_DESKTOP_MODE; else process.env.PA_DESKTOP_MODE = prev.mode;
	}
});

test("settings.get and settings.set use isolated desktop agent dir", async () => {
	const ctx = await makeTempBridge();
	try {
		await writeFile(join(ctx.dir, "settings.json"), JSON.stringify({ defaultProvider: "desktop-p", defaultModel: "m1" }), "utf8");
		const got: any = await ctx.bridge.handleRequest("settings.get", {});
		assert.equal(got.path, join(ctx.dir, "settings.json"));
		assert.equal(got.settings.defaultProvider, "desktop-p");
		assert.equal(got.daemon.agentDir, ctx.dir);

		const setRes: any = await ctx.bridge.handleRequest("settings.set", { key: "steeringMode", value: "all" });
		assert.equal(setRes.path, join(ctx.dir, "settings.json"));
		const onDisk = JSON.parse(await readFile(join(ctx.dir, "settings.json"), "utf8"));
		assert.equal(onDisk.steeringMode, "all");
		assert.equal(onDisk.defaultProvider, "desktop-p");
	} finally {
		await ctx.cleanup();
	}
});

test("provider and model CRUD preserves existing models and cleans settings", async () => {
	const ctx = await makeTempBridge();
	try {
		const p1: any = await ctx.bridge.handleRequest("providers.upsert", {
			providerId: "custom-openai",
			name: "Custom OpenAI",
			baseUrl: "https://api.example.com/v1/",
			apiKey: "sk-test-123",
			api: "openai-completions",
		});
		assert.equal(p1.saved, true);
		assert.equal(p1.provider.baseUrl, "https://api.example.com/v1");
		assert.equal(p1.defaultProvider, "custom-openai");

		const m1: any = await ctx.bridge.handleRequest("models.upsert", {
			providerId: "custom-openai",
			model: { id: "my-model-1", contextWindow: 64000, maxTokens: 4096, reasoning: true },
		});
		assert.equal(m1.provider.models.length, 1);
		assert.equal(m1.provider.models[0].contextWindow, 64000);

		// upsert provider again must keep models and keep omitted apiKey
		await ctx.bridge.handleRequest("providers.upsert", {
			providerId: "custom-openai",
			name: "Renamed",
			baseUrl: "https://api.example.com/v1",
		});
		const listed: any = await ctx.bridge.handleRequest("providers.list", {});
		assert.equal(listed.providers.length, 1);
		assert.equal(listed.providers[0].name, "Renamed");
		assert.equal(listed.providers[0].apiKey, "sk-test-123");
		assert.equal(listed.providers[0].models.length, 1);
		assert.equal(listed.defaultModel, "my-model-1");

		// duplicate upsert updates instead of duplicating
		await ctx.bridge.handleRequest("models.upsert", {
			providerId: "custom-openai",
			model: { id: "my-model-1", contextWindow: 200000 },
		});
		const afterUpdate: any = await ctx.bridge.handleRequest("providers.list", {});
		assert.equal(afterUpdate.providers[0].models.length, 1);
		assert.equal(afterUpdate.providers[0].models[0].contextWindow, 200000);

		// delete model updates defaultModel
		await ctx.bridge.handleRequest("models.delete", { providerId: "custom-openai", modelId: "my-model-1" });
		const afterDelModel: any = await ctx.bridge.handleRequest("providers.list", {});
		assert.equal(afterDelModel.providers[0].models.length, 0);
		assert.equal(afterDelModel.defaultModel, "");

		// delete provider clears defaultProvider
		await ctx.bridge.handleRequest("providers.delete", { providerId: "custom-openai" });
		const afterDelProv: any = await ctx.bridge.handleRequest("providers.list", {});
		assert.equal(afterDelProv.providers.length, 0);
		assert.equal(afterDelProv.defaultProvider, "");
	} finally {
		await ctx.cleanup();
	}
});

test("providers.fetchRemoteModels maps OpenAI and Anthropic formats and headers", async () => {
	const ctx = await makeTempBridge();
	try {
		await ctx.bridge.handleRequest("providers.upsert", {
			providerId: "remote-p",
			baseUrl: "https://remote.example.com/v1",
			apiKey: "stored-key",
			api: "openai-completions",
		});
		const { fetchRemoteModels } = await import("../src/settings-store.ts");
		let capturedUrl = "";
		let capturedInit: any;
		const fakeFetch = async (url: string, init: any) => {
			capturedUrl = url;
			capturedInit = init;
			return {
				ok: true,
				status: 200,
				text: async () => JSON.stringify({
					data: [
						{ id: "o3-mini", context_length: 200000 },
						{ id: "plain-model", max_context_length: 32000 },
						{ id: "no-ctx" },
					],
				}),
			};
		};
		const res: any = await fetchRemoteModels({ baseUrl: "https://remote.example.com/v1/", providerId: "remote-p", apiKey: "" }, fakeFetch);
		assert.equal(res.ok, true);
		assert.equal(capturedUrl, "https://remote.example.com/v1/models");
		assert.equal(capturedInit.headers.Authorization, "Bearer stored-key");
		assert.equal(res.models.length, 3);
		assert.equal(res.models[0].contextWindow, 200000);
		assert.equal(res.models[0].reasoning, true);
		assert.equal(res.models[1].contextWindow, 32000);
		assert.equal(res.models[2].contextWindow, 128000);
		assert.equal(res.models[2].maxTokens, 8192);

		// anthropic headers
		const anthRes: any = await fetchRemoteModels({ baseUrl: "https://api.anthropic.com/v1", apiKey: "ant-key", api: "anthropic-messages" }, async (url: string, init: any) => {
			assert.equal(init.headers["x-api-key"], "ant-key");
			assert.equal(init.headers["anthropic-version"], "2023-06-01");
			assert.equal(init.headers.Authorization, undefined);
			return { ok: true, status: 200, text: async () => JSON.stringify({ data: [{ id: "claude-sonnet-4-5" }] }) };
		});
		assert.equal(anthRes.ok, true);

		// HTTP error reported cleanly without throwing
		const errRes: any = await fetchRemoteModels({ baseUrl: "https://bad.example.com/v1" }, async () => ({
			ok: false,
			status: 401,
			statusText: "Unauthorized",
			text: async () => JSON.stringify({ error: { message: "bad key" } }),
		}));
		assert.equal(errRes.ok, false);
		assert.equal(errRes.status, 401);
		assert.ok(errRes.error.includes("bad key"));
	} finally {
		await ctx.cleanup();
	}
});
