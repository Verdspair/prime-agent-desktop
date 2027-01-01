import { tmpdir } from "node:os";
import { join } from "node:path";
import type { AgentMessage, ThinkingLevel } from "@earendil-works/pi-agent-core";
import { type Api, clampThinkingLevel, getModel, getSupportedThinkingLevels, type Model } from "@earendil-works/pi-ai";
import { describe, expect, it } from "vitest";
import type { ActiveSessionState, DaemonSocketClient } from "../src/modes/daemon/active-session-state.js";
import { AgentDaemon } from "../src/modes/daemon/daemon-mode.js";
import type { DaemonCommand, DaemonResponse } from "../src/modes/daemon/daemon-protocol.js";
import { summaryForActiveSession } from "../src/modes/daemon/daemon-session-list.js";

function makeThinkingState(options: {
	activeSessionId: string;
	model: Model<Api>;
	thinkingLevel?: ThinkingLevel;
}): ActiveSessionState {
	let currentModel: Model<Api> = options.model;
	let currentThinking: ThinkingLevel = options.thinkingLevel ?? clampThinkingLevel(options.model, "medium");

	const session = {
		get model() {
			return currentModel;
		},
		set model(next: Model<Api>) {
			currentModel = next;
		},
		get thinkingLevel() {
			return currentThinking;
		},
		setThinkingLevel(level: ThinkingLevel) {
			currentThinking = clampThinkingLevel(currentModel, level);
		},
		getAvailableThinkingLevels(): ThinkingLevel[] {
			return getSupportedThinkingLevels(currentModel);
		},
		isStreaming: false,
		isCompacting: false,
		isBashRunning: false,
		sessionFile: undefined,
		sessionId: `session-${options.activeSessionId}`,
		rlmDepth: 0,
		sessionName: `session ${options.activeSessionId}`,
		sessionManager: {
			getCwd: () => "/tmp/project",
			getHeader: () => ({ timestamp: "2026-05-01T00:00:00.000Z" }),
			getSessionDir: () => "/tmp/sessions",
			hasUserContent: () => false,
		},
		messages: [] as AgentMessage[],
		getRlmChildSnapshots: () => [],
		getOwnUsageSummary: () => undefined,
		hasRunningRlmChildren: () => false,
		hasAcceptedPromptInFlight: false,
		unfinishedActionCount: 0,
		isSessionActive: false,
		getCurrentRecap: () => undefined,
		_contextTokensForCurrentMessages: () => undefined,
		getSessionActionSnapshot: () => ({ queuedCount: 0, steering: [], followUps: [] }),
		state: {
			streamingMessage: undefined,
			pendingToolCalls: new Set<string>(),
		},
	};

	return {
		activeSessionId: options.activeSessionId,
		clients: new Set<DaemonSocketClient>(),
		lastEventSequence: 0,
		summaryState: undefined,
		runtime: {
			metadata: { kind: "top-level", createdAt: 1 },
			diagnostics: [],
			session,
		},
	} as unknown as ActiveSessionState;
}

describe("daemon thinking-level capability propagation", () => {
	it("includes model-aware availableThinkingLevels in SessionSummary and invalidates memo on model switch", () => {
		const gpt52 = getModel("prime-inference", "openai/gpt-5.2");
		const flash = getModel("google-vertex", "gemini-1.5-flash");
		const gemini25 = getModel("prime-inference", "google/gemini-2.5-pro");
		const opus47 = getModel("prime-inference", "anthropic/claude-opus-4.7");

		const sGpt = summaryForActiveSession(makeThinkingState({ activeSessionId: "s-gpt", model: gpt52 }));
		expect((sGpt as { availableThinkingLevels?: ThinkingLevel[] }).availableThinkingLevels).toEqual([
			"off",
			"low",
			"medium",
			"high",
			"xhigh",
		]);

		const sFlash = summaryForActiveSession(makeThinkingState({ activeSessionId: "s-flash", model: flash }));
		expect((sFlash as { availableThinkingLevels?: ThinkingLevel[] }).availableThinkingLevels).toEqual(["off"]);

		const sGemini25 = summaryForActiveSession(makeThinkingState({ activeSessionId: "s-g25", model: gemini25 }));
		expect((sGemini25 as { availableThinkingLevels?: ThinkingLevel[] }).availableThinkingLevels).toEqual(["high"]);

		const sOpus = summaryForActiveSession(makeThinkingState({ activeSessionId: "s-opus", model: opus47 }));
		expect((sOpus as { availableThinkingLevels?: ThinkingLevel[] }).availableThinkingLevels).toEqual([
			"off",
			"low",
			"medium",
			"high",
			"xhigh",
			"max",
		]);

		// Memoization must invalidate when session.model switches to a model with different thinkingLevelMap.
		const mutableState = makeThinkingState({ activeSessionId: "s-switch", model: gpt52, thinkingLevel: "xhigh" });
		const first = summaryForActiveSession(mutableState);
		expect((first as { availableThinkingLevels?: ThinkingLevel[] }).availableThinkingLevels).toEqual([
			"off",
			"low",
			"medium",
			"high",
			"xhigh",
		]);
		(mutableState.runtime.session as unknown as { model: Model<Api> }).model = opus47;
		const second = summaryForActiveSession(mutableState);
		expect((second as { availableThinkingLevels?: ThinkingLevel[] }).availableThinkingLevels).toEqual([
			"off",
			"low",
			"medium",
			"high",
			"xhigh",
			"max",
		]);
	});

	it("returns authoritative thinkingLevel, availableThinkingLevels, and clamped metadata from daemon set_thinking_level", async () => {
		const gpt52 = getModel("prime-inference", "openai/gpt-5.2");
		const state = makeThinkingState({ activeSessionId: "act-gpt52", model: gpt52, thinkingLevel: "medium" });
		const socketPath =
			process.platform === "win32"
				? "\\\\.\\pipe\\prime-agent-thinking-test"
				: join(tmpdir(), "prime-agent-thinking-test.sock");
		const daemon = new AgentDaemon(socketPath, {
			defaultSessionConfig: { agentDir: join(tmpdir(), "prime-agent-thinking-agent"), cwd: tmpdir() },
			createRuntime: async () => {
				throw new Error("unexpected runtime creation");
			},
		});
		const internals = daemon as unknown as {
			sessions: Map<string, ActiveSessionState>;
			handleCommand(client: DaemonSocketClient, command: DaemonCommand): Promise<DaemonResponse>;
		};
		internals.sessions.set(state.activeSessionId, state);
		const client = {
			id: "c1",
			attachedSessions: new Set([state.activeSessionId]),
			activeSessionId: state.activeSessionId,
		} as unknown as DaemonSocketClient;

		const accepted = await internals.handleCommand(client, {
			id: "req-1",
			type: "set_thinking_level",
			activeSessionId: state.activeSessionId,
			level: "xhigh",
		});
		expect(accepted.success).toBe(true);
		expect((accepted as { data?: unknown }).data).toEqual({
			thinkingLevel: "xhigh",
			availableThinkingLevels: ["off", "low", "medium", "high", "xhigh"],
			requestedLevel: "xhigh",
			clamped: false,
			changed: true,
		});

		// Request unsupported "max" when already at "xhigh": backend clamps silently back to "xhigh".
		const clamped = await internals.handleCommand(client, {
			id: "req-2",
			type: "set_thinking_level",
			activeSessionId: state.activeSessionId,
			level: "max",
		});
		expect(clamped.success).toBe(true);
		expect((clamped as { data?: unknown }).data).toEqual({
			thinkingLevel: "xhigh",
			availableThinkingLevels: ["off", "low", "medium", "high", "xhigh"],
			requestedLevel: "max",
			clamped: true,
			changed: false,
		});
	});

	it("handles custom models.json models (reasoning true/false and custom thinkingLevelMap)", () => {
		const base = getModel("google-vertex", "gemini-1.5-flash");
		const customReasoning: Model<Api> = {
			...base,
			provider: "custom-provider",
			id: "custom-reasoner",
			reasoning: true,
			thinkingLevelMap: undefined,
		};
		const customNonReasoning: Model<Api> = {
			...base,
			provider: "custom-provider",
			id: "custom-plain",
			reasoning: false,
			thinkingLevelMap: undefined,
		};
		const customMapped: Model<Api> = {
			...base,
			provider: "custom-provider",
			id: "custom-mapped",
			reasoning: true,
			thinkingLevelMap: { off: null, minimal: null, xhigh: "xhigh" },
		};

		const s1 = summaryForActiveSession(makeThinkingState({ activeSessionId: "act-c1", model: customReasoning }));
		expect(s1.availableThinkingLevels).toEqual(["off", "minimal", "low", "medium", "high"]);

		const s2 = summaryForActiveSession(makeThinkingState({ activeSessionId: "act-c2", model: customNonReasoning }));
		expect(s2.availableThinkingLevels).toEqual(["off"]);
		expect(s2.thinkingLevel).toBe("off");

		const s3 = summaryForActiveSession(makeThinkingState({ activeSessionId: "act-c3", model: customMapped }));
		expect(s3.availableThinkingLevels).toEqual(["low", "medium", "high", "xhigh"]);
	});
});
