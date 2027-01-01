import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import type { ThinkingLevel } from "@earendil-works/pi-agent-core";
import { type Api, clampThinkingLevel, getModel, getSupportedThinkingLevels, type Model } from "@earendil-works/pi-ai";

process.env.PA_DAEMON_SOCKET =
	process.platform === "win32"
		? "\\\\.\\pipe\\pa-gui-host-thinking-test-inert"
		: join(tmpdir(), "pa-gui-host-thinking-test-inert.sock");
delete process.env.PA_DESKTOP_AGENT_DIR;

const { DaemonBridge } = await import("../src/daemon-bridge.ts");

const MODEL_GPT52 = getModel("prime-inference", "openai/gpt-5.2");
const MODEL_FLASH = getModel("google-vertex", "gemini-1.5-flash");
const MODEL_GEMINI25 = getModel("prime-inference", "google/gemini-2.5-pro");
const MODEL_OPUS47 = getModel("prime-inference", "anthropic/claude-opus-4.7");
const MODEL_GROK = getModel("prime-inference", "x-ai/grok-4.20-multi-agent");

const MODEL_CUSTOM_REASONING: Model<Api> = {
	...MODEL_FLASH,
	provider: "custom-local",
	id: "custom-reasoner",
	name: "Custom Reasoner",
	reasoning: true,
	thinkingLevelMap: undefined,
};
const MODEL_CUSTOM_MAPPED: Model<Api> = {
	...MODEL_FLASH,
	provider: "custom-local",
	id: "custom-mapped",
	name: "Custom Mapped",
	reasoning: true,
	thinkingLevelMap: { off: null, minimal: null, low: "low", high: "high", max: "max" },
};
const MODEL_CUSTOM_NON_REASONING: Model<Api> = {
	...MODEL_FLASH,
	provider: "custom-local",
	id: "custom-plain",
	name: "Custom Plain",
	reasoning: false,
	thinkingLevelMap: undefined,
};
const MODEL_CUSTOM_ALL_NULL: Model<Api> = {
	...MODEL_FLASH,
	provider: "custom-local",
	id: "custom-all-null",
	name: "Custom All Null",
	reasoning: true,
	thinkingLevelMap: { off: null, minimal: null, low: null, medium: null, high: null, xhigh: null, max: null },
};

const ALL_MODELS: Model<Api>[] = [
	MODEL_GPT52,
	MODEL_FLASH,
	MODEL_GEMINI25,
	MODEL_OPUS47,
	MODEL_GROK,
	MODEL_CUSTOM_REASONING,
	MODEL_CUSTOM_MAPPED,
	MODEL_CUSTOM_NON_REASONING,
	MODEL_CUSTOM_ALL_NULL,
];

function makeThinkingConn(
	activeSessionId: string,
	initialModel: Model<Api>,
	initialThinking: ThinkingLevel,
	options?: { deferEvents?: boolean; omitAvailableLevels?: boolean },
) {
	const listeners = new Set<(ev: any) => void>();
	const deferredEvents: any[] = [];
	let deferring = options?.deferEvents ?? false;
	let flushCount = 0;
	let currentModel: Model<Api> = initialModel;
	let currentThinking: ThinkingLevel = clampThinkingLevel(initialModel, initialThinking);
	let disposed = false;

	const conn = {
		get disposed() {
			return disposed;
		},
		get flushCount() {
			return flushCount;
		},
		get currentModel() {
			return currentModel;
		},
		get currentThinking() {
			return currentThinking;
		},
		emit(ev: any) {
			if (deferring) {
				deferredEvents.push(ev);
				return;
			}
			for (const fn of listeners) fn(ev);
		},
		subscribe(fn: (ev: any) => void) {
			listeners.add(fn);
			return () => listeners.delete(fn);
		},
		async getState() {
			return {
				activeSessionId,
				sessionId: `sess-${activeSessionId}`,
				cwd: process.cwd(),
				isStreaming: false,
				isCompacting: false,
				model: currentModel,
				thinkingLevel: currentThinking,
				...(options?.omitAvailableLevels
					? {}
					: { availableThinkingLevels: getSupportedThinkingLevels(currentModel) }),
				steeringMode: "one-at-a-time",
				followUpMode: "one-at-a-time",
				autoCompactionEnabled: true,
			};
		},
		async getInitialSnapshot() {
			return { state: await conn.getState(), messages: [] };
		},
		async flushBufferedSessionEvents() {
			flushCount += 1;
			deferring = false;
			for (const ev of deferredEvents.splice(0)) {
				for (const fn of listeners) fn(ev);
			}
		},
		async getModelCatalog() {
			return { models: ALL_MODELS, configuredProviders: ["prime-inference", "google-vertex"] };
		},
		async getAvailableModels() {
			return ALL_MODELS;
		},
		async setModel(provider: string, modelId: string) {
			const found = ALL_MODELS.find((m) => m.provider === provider && m.id === modelId);
			if (!found) throw new Error(`Model not found: ${provider}/${modelId}`);
			currentModel = found;
			currentThinking = clampThinkingLevel(found, currentThinking);
			return found;
		},
		async setThinkingLevel(level: ThinkingLevel) {
			currentThinking = clampThinkingLevel(currentModel, level);
		},
		async getSessionStats() {
			return {
				userMessages: 1,
				assistantMessages: 1,
				toolCalls: 0,
				toolResults: 0,
				totalMessages: 2,
				cost: 0,
				tokens: { input: 100, output: 50, cacheRead: 0, cacheWrite: 0, total: 150 },
			};
		},
		async watchSession(_targetId: string) {
			const wListeners = new Set<(ev: any) => void>();
			return {
				subscribe(fn: (ev: any) => void) {
					wListeners.add(fn);
					return () => wListeners.delete(fn);
				},
				async close() {
					wListeners.clear();
				},
			};
		},
		async dispose() {
			disposed = true;
			listeners.clear();
		},
	};
	return conn;
}

async function makeFixture() {
	const dir = await mkdtemp(join(tmpdir(), "pa-thinking-levels-"));
	const prevAgentDir = process.env.PA_DESKTOP_AGENT_DIR;
	process.env.PA_DESKTOP_AGENT_DIR = dir;

	const primaryConn = makeThinkingConn("act-primary", MODEL_GPT52, "xhigh");
	const watchedConn = makeThinkingConn("act-watched", MODEL_OPUS47, "high");
	const clientRequests: Array<{ type: string; [k: string]: unknown }> = [];

	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		waitForHello: async () => ({}),
		onClose: () => () => {},
		request: async (cmd: { type: string; [k: string]: unknown }) => {
			clientRequests.push(cmd);
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{
								id: "act-primary",
								activeSessionId: "act-primary",
								sessionId: "sess-act-primary",
								cwd: process.cwd(),
								model: primaryConn.currentModel,
								thinkingLevel: primaryConn.currentThinking,
								availableThinkingLevels: getSupportedThinkingLevels(primaryConn.currentModel),
								isStreaming: false,
								isCompacting: false,
								attachedClients: 1,
								messageCount: 0,
							},
							{
								id: "act-watched",
								activeSessionId: "act-watched",
								sessionId: "sess-act-watched",
								cwd: process.cwd(),
								model: watchedConn.currentModel,
								thinkingLevel: watchedConn.currentThinking,
								availableThinkingLevels: getSupportedThinkingLevels(watchedConn.currentModel),
								isStreaming: false,
								isCompacting: false,
								attachedClients: 0,
								messageCount: 0,
							},
						],
					},
				};
			}
			if (cmd.type === "get_connection_state") {
				const target = cmd.activeSessionId === "act-watched" ? watchedConn : primaryConn;
				return { success: true, data: await target.getState() };
			}
			if (cmd.type === "get_session_stats") {
				const target = cmd.activeSessionId === "act-watched" ? watchedConn : primaryConn;
				return { success: true, data: await target.getSessionStats() };
			}
			return { success: true, data: {} };
		},
	};

	const attachedIds: string[] = [];
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async (_client: any, activeSessionId: string) => {
			attachedIds.push(activeSessionId);
			if (activeSessionId === "act-watched") return watchedConn as any;
			return primaryConn as any;
		},
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-primary", fakeClient);

	return {
		dir,
		bridge,
		primaryConn,
		watchedConn,
		clientRequests,
		attachedIds,
		async cleanup() {
			if (prevAgentDir === undefined) delete process.env.PA_DESKTOP_AGENT_DIR;
			else process.env.PA_DESKTOP_AGENT_DIR = prevAgentDir;
			await rm(dir, { recursive: true, force: true });
		},
	};
}

test("models.list attaches supportedThinkingLevels while preserving reasoning and thinkingLevelMap", async () => {
	const fx = await makeFixture();
	try {
		const res = (await fx.bridge.handleRequest("models.list", {})) as {
			models: Array<{
				provider: string;
				id: string;
				reasoning: boolean;
				thinkingLevelMap?: Record<string, string | null>;
				supportedThinkingLevels?: string[];
			}>;
			configuredProviders?: string[];
		};
		assert.deepEqual(res.configuredProviders, ["prime-inference", "google-vertex"]);
		const byKey = new Map(res.models.map((m) => [`${m.provider}/${m.id}`, m]));

		assert.deepEqual(byKey.get("prime-inference/openai/gpt-5.2")?.supportedThinkingLevels, [
			"off",
			"low",
			"medium",
			"high",
			"xhigh",
		]);
		assert.equal(byKey.get("prime-inference/openai/gpt-5.2")?.reasoning, true);
		assert.equal(byKey.get("prime-inference/openai/gpt-5.2")?.thinkingLevelMap?.max, null);

		assert.deepEqual(byKey.get("google-vertex/gemini-1.5-flash")?.supportedThinkingLevels, ["off"]);
		assert.equal(byKey.get("google-vertex/gemini-1.5-flash")?.reasoning, false);

		assert.deepEqual(byKey.get("prime-inference/google/gemini-2.5-pro")?.supportedThinkingLevels, ["high"]);
		assert.deepEqual(byKey.get("prime-inference/anthropic/claude-opus-4.7")?.supportedThinkingLevels, [
			"off",
			"low",
			"medium",
			"high",
			"xhigh",
			"max",
		]);
		assert.deepEqual(byKey.get("prime-inference/x-ai/grok-4.20-multi-agent")?.supportedThinkingLevels, [
			"low",
			"medium",
			"high",
			"xhigh",
		]);
	} finally {
		await fx.cleanup();
	}
});

test("thinking.set returns post-clamp thinkingLevel, clamped flag, and availableThinkingLevels", async () => {
	const fx = await makeFixture();
	try {
		// Primary is on openai/gpt-5.2 already at "xhigh"; requesting unsupported "max" clamps back to "xhigh".
		const clamped = (await fx.bridge.handleRequest("thinking.set", { level: "max" })) as Record<string, unknown>;
		assert.equal(clamped.thinkingLevel, "xhigh");
		assert.equal(clamped.requestedLevel, "max");
		assert.equal(clamped.clamped, true);
		assert.deepEqual(clamped.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh"]);
		assert.equal(clamped.activeSessionId, "act-primary");

		// Requesting supported "medium" returns unclamped result.
		const accepted = (await fx.bridge.handleRequest("thinking.set", { level: "medium" })) as Record<string, unknown>;
		assert.equal(accepted.thinkingLevel, "medium");
		assert.equal(accepted.requestedLevel, "medium");
		assert.equal(accepted.clamped, false);
		assert.deepEqual(accepted.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh"]);
	} finally {
		await fx.cleanup();
	}
});

test("model.set returns enriched model plus post-switch clamped thinkingLevel and availableThinkingLevels", async () => {
	const fx = await makeFixture();
	try {
		// Switch to opus-4.7 and set "max".
		const toOpus = (await fx.bridge.handleRequest("model.set", {
			model: "prime-inference/anthropic/claude-opus-4.7",
		})) as any;
		assert.deepEqual(toOpus.model.supportedThinkingLevels, ["off", "low", "medium", "high", "xhigh", "max"]);
		assert.deepEqual(toOpus.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh", "max"]);
		assert.equal(toOpus.thinkingLevel, "xhigh");

		await fx.bridge.handleRequest("thinking.set", { level: "max" });
		assert.equal(fx.primaryConn.currentThinking, "max");

		// Switch from opus-4.7 ("max") to gpt-5.2 -> must clamp to "xhigh".
		const toGpt = (await fx.bridge.handleRequest("model.set", {
			model: "prime-inference/openai/gpt-5.2",
		})) as any;
		assert.equal(toGpt.thinkingLevel, "xhigh");
		assert.deepEqual(toGpt.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh"]);
		assert.deepEqual(toGpt.model.supportedThinkingLevels, ["off", "low", "medium", "high", "xhigh"]);

		// Switch to non-reasoning gemini-1.5-flash -> must clamp to "off".
		const toFlash = (await fx.bridge.handleRequest("model.set", {
			model: "google-vertex/gemini-1.5-flash",
		})) as any;
		assert.equal(toFlash.thinkingLevel, "off");
		assert.deepEqual(toFlash.availableThinkingLevels, ["off"]);
		assert.deepEqual(toFlash.model.supportedThinkingLevels, ["off"]);
	} finally {
		await fx.cleanup();
	}
});

test("thinking.set and model.set attach watched-only non-primary sessions on demand", async () => {
	const fx = await makeFixture();
	try {
		// "act-watched" is NOT yet attached in gui-host sessions map; only watch it first.
		await fx.bridge.handleRequest("session.watch", { sessionId: "act-watched" });

		const thinkRes = (await fx.bridge.handleRequest("thinking.set", {
			sessionId: "act-watched",
			level: "max",
		})) as any;
		assert.equal(thinkRes.thinkingLevel, "max");
		assert.equal(thinkRes.clamped, false);
		assert.equal(thinkRes.activeSessionId, "act-watched");
		assert.deepEqual(thinkRes.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh", "max"]);
		assert.ok(fx.attachedIds.includes("act-watched"), "expected on-demand attach for act-watched");

		const modelRes = (await fx.bridge.handleRequest("model.set", {
			sessionId: "act-watched",
			model: "prime-inference/x-ai/grok-4.20-multi-agent",
		})) as any;
		assert.equal(modelRes.thinkingLevel, "xhigh");
		assert.deepEqual(modelRes.availableThinkingLevels, ["low", "medium", "high", "xhigh"]);
		assert.equal(modelRes.activeSessionId, "act-watched");
		// Primary session must remain completely untouched.
		assert.equal(fx.primaryConn.currentModel.id, "openai/gpt-5.2");
		assert.equal(fx.primaryConn.currentThinking, "xhigh");
	} finally {
		await fx.cleanup();
	}
});

test("settings.set for defaultThinkingLevel persists without mutating primary session", async () => {
	const fx = await makeFixture();
	try {
		await writeFile(join(fx.dir, "settings.json"), JSON.stringify({ defaultThinkingLevel: "medium" }), "utf8");
		const res = (await fx.bridge.handleRequest("settings.set", {
			key: "defaultThinkingLevel",
			value: "max",
		})) as any;
		assert.equal(res.saved, true);
		const onDisk = JSON.parse(await readFile(join(fx.dir, "settings.json"), "utf8"));
		assert.equal(onDisk.defaultThinkingLevel, "max");
		const sentThinkingCmds = fx.clientRequests.filter((c) => c.type === "set_thinking_level");
		assert.equal(
			sentThinkingCmds.length,
			0,
			`saving global defaultThinkingLevel must NOT send set_thinking_level to primary session, saw ${JSON.stringify(sentThinkingCmds)}`,
		);
	} finally {
		await fx.cleanup();
	}
});

test("session.stats and settings.get propagate availableThinkingLevels", async () => {
	const fx = await makeFixture();
	try {
		const stats = (await fx.bridge.handleRequest("session.stats", { sessionId: "act-primary" })) as any;
		assert.equal(stats.thinkingLevel, "xhigh");
		assert.deepEqual(stats.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh"]);

		const settings = (await fx.bridge.handleRequest("settings.get", {})) as any;
		assert.equal(settings.daemon.thinkingLevel, "xhigh");
		assert.deepEqual(settings.daemon.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh"]);
	} finally {
		await fx.cleanup();
	}
});

test("watched-only on-demand attach via thinking.set flushes deferred events and keeps streaming live", async () => {
	const fx = await makeFixture();
	try {
		const deferredWatched = makeThinkingConn("act-watched", MODEL_OPUS47, "high", { deferEvents: true });
		const b = fx.bridge as any;
		const origAttach = b.deps.attach;
		b.deps.attach = async (client: any, activeSessionId: string) => {
			if (activeSessionId === "act-watched") return deferredWatched;
			return origAttach(client, activeSessionId);
		};

		const pushed: Array<{ event: string; sessionId?: string; data: any }> = [];
		const origPush = b.push.bind(b);
		b.push = (event: string, data: any, sessionId?: string) => {
			pushed.push({ event, sessionId, data });
			return origPush(event, data, sessionId);
		};

		await fx.bridge.handleRequest("session.watch", { sessionId: "act-watched" });
		const res = (await fx.bridge.handleRequest("thinking.set", {
			sessionId: "act-watched",
			level: "max",
		})) as any;
		assert.equal(res.thinkingLevel, "max");
		assert.ok(
			deferredWatched.flushCount >= 1,
			"on-demand attach must flush deferred session events so replacing the watcher never deafens the pane",
		);

		deferredWatched.emit({
			type: "session_event",
			event: { type: "thinking_level_changed", level: "max" },
		});
		const delivered = pushed.filter(
			(p) =>
				p.event === "session.event" &&
				p.sessionId === "act-watched" &&
				p.data?.event?.type === "thinking_level_changed",
		);
		assert.equal(delivered.length, 1, "live events after watched-only attach must stream immediately");
		assert.equal(b.primary.activeSessionId, "act-primary", "primary focus must not be disturbed");
	} finally {
		await fx.cleanup();
	}
});

test("models.list and model.set compute supportedThinkingLevels for custom models.json models safely", async () => {
	const fx = await makeFixture();
	try {
		const res = (await fx.bridge.handleRequest("models.list", {})) as {
			models: Array<{ provider: string; id: string; supportedThinkingLevels?: string[] }>;
		};
		const byKey = new Map(res.models.map((m) => [`${m.provider}/${m.id}`, m]));

		assert.deepEqual(byKey.get("custom-local/custom-reasoner")?.supportedThinkingLevels, [
			"off",
			"minimal",
			"low",
			"medium",
			"high",
		]);
		assert.deepEqual(byKey.get("custom-local/custom-mapped")?.supportedThinkingLevels, [
			"low",
			"medium",
			"high",
			"max",
		]);
		assert.deepEqual(byKey.get("custom-local/custom-plain")?.supportedThinkingLevels, ["off"]);
		assert.deepEqual(
			byKey.get("custom-local/custom-all-null")?.supportedThinkingLevels,
			["off"],
			"pathological all-null custom thinkingLevelMap must fall back safely to ['off'] instead of []",
		);

		const switched = (await fx.bridge.handleRequest("model.set", {
			model: "custom-local/custom-mapped",
		})) as any;
		assert.deepEqual(switched.model.supportedThinkingLevels, ["low", "medium", "high", "max"]);
		assert.deepEqual(switched.availableThinkingLevels, ["low", "medium", "high", "max"]);
	} finally {
		await fx.cleanup();
	}
});

test("session.stats derives availableThinkingLevels from state.model when older daemon omits the array", async () => {
	const fx = await makeFixture();
	try {
		const legacyConn = makeThinkingConn("act-legacy", MODEL_GPT52, "medium", { omitAvailableLevels: true });
		const b = fx.bridge as any;
		b.registerSessionEntry(legacyConn, "act-legacy", b.client);

		const stats = (await fx.bridge.handleRequest("session.stats", { sessionId: "act-legacy" })) as any;
		assert.equal(stats.thinkingLevel, "medium");
		assert.deepEqual(stats.availableThinkingLevels, ["off", "low", "medium", "high", "xhigh"]);
	} finally {
		await fx.cleanup();
	}
});
