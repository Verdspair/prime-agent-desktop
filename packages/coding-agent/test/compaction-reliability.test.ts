import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { AgentMessage } from "@earendil-works/pi-agent-core";
import type { AssistantMessage, Model, Usage } from "@earendil-works/pi-ai";
import { fauxAssistantMessage } from "@earendil-works/pi-ai";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
	type CompactionSettings,
	compact,
	DEFAULT_COMPACTION_SETTINGS,
	estimateSummaryRequestTokens,
	findCutPoint,
	prepareCompaction,
} from "../src/core/compaction/index.js";
import type {
	BranchSummaryEntry,
	CompactionEntry,
	CustomEntry,
	CustomMessageEntry,
	LabelEntry,
	ModelChangeEntry,
	SessionEntry,
	SessionInfoEntry,
	SessionMessageEntry,
	ThinkingLevelChangeEntry,
} from "../src/core/session-manager.js";

function mockUsage(input = 100, output = 50): Usage {
	return {
		input,
		output,
		cacheRead: 0,
		cacheWrite: 0,
		totalTokens: input + output,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
	};
}

function userMsg(text: string): AgentMessage {
	return { role: "user", content: text, timestamp: Date.now() };
}

function assistantMsg(text: string, usage?: Usage): AssistantMessage {
	return {
		role: "assistant",
		content: [{ type: "text", text }],
		usage: usage ?? mockUsage(),
		stopReason: "stop",
		timestamp: Date.now(),
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
	};
}

function abortedAssistantMsg(errorMessage = "Request was aborted"): AssistantMessage {
	return {
		role: "assistant",
		content: [],
		usage: mockUsage(0, 0),
		stopReason: "aborted",
		errorMessage,
		timestamp: Date.now(),
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
	};
}

const TEST_MODEL = {
	id: "faux-1",
	name: "Faux 1",
	api: "faux-api",
	provider: "faux",
	baseUrl: "http://localhost",
	reasoning: false,
	input: ["text"],
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	contextWindow: 128_000,
	maxTokens: 16_384,
} as unknown as Model<string>;

class EntryBuilder {
	private counter = 0;
	private lastId: string | null = null;

	private nextHeader(): { id: string; parentId: string | null; timestamp: string } {
		const id = `e-${this.counter++}`;
		const parentId = this.lastId;
		this.lastId = id;
		return { id, parentId, timestamp: new Date().toISOString() };
	}

	message(message: AgentMessage): SessionMessageEntry {
		return { type: "message", ...this.nextHeader(), message };
	}

	compaction(summary: string, firstKeptEntryId: string): CompactionEntry {
		return { type: "compaction", ...this.nextHeader(), summary, firstKeptEntryId, tokensBefore: 10_000 };
	}

	modelChange(provider = "anthropic", modelId = "claude-opus-4"): ModelChangeEntry {
		return { type: "model_change", ...this.nextHeader(), provider, modelId };
	}

	thinkingChange(thinkingLevel = "high"): ThinkingLevelChangeEntry {
		return { type: "thinking_level_change", ...this.nextHeader(), thinkingLevel };
	}

	label(targetId: string, label: string): LabelEntry {
		return { type: "label", ...this.nextHeader(), targetId, label };
	}

	custom(customType = "meta", data: unknown = { ok: true }): CustomEntry {
		return { type: "custom", ...this.nextHeader(), customType, data };
	}

	sessionInfo(name = "Renamed"): SessionInfoEntry {
		return { type: "session_info", ...this.nextHeader(), name };
	}

	customMessage(customType = "note", content = "custom note"): CustomMessageEntry {
		return { type: "custom_message", ...this.nextHeader(), customType, content, display: true };
	}

	branchSummary(summary = "branch summary", fromId = "old-leaf"): BranchSummaryEntry {
		return { type: "branch_summary", ...this.nextHeader(), summary, fromId };
	}
}

describe("Compaction reliability (Critical #4 & Medium #19)", () => {
	let tempAgentDir: string;
	const originalAgentDir = process.env.PI_CODING_AGENT_DIR;

	beforeEach(() => {
		tempAgentDir = mkdtempSync(join(tmpdir(), "pi-compaction-reliability-"));
		process.env.PI_CODING_AGENT_DIR = tempAgentDir;
	});

	afterEach(() => {
		if (originalAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
		else process.env.PI_CODING_AGENT_DIR = originalAgentDir;
		rmSync(tempAgentDir, { recursive: true, force: true });
	});

	describe("Critical #4: non-message entries before turn boundaries & split-turn previousSummary preservation", () => {
		it.each([
			{ name: "model_change", makeMeta: (b: EntryBuilder) => b.modelChange() },
			{ name: "thinking_level_change", makeMeta: (b: EntryBuilder) => b.thinkingChange() },
			{ name: "label", makeMeta: (b: EntryBuilder) => b.label("e-0", "checkpoint") },
			{ name: "custom", makeMeta: (b: EntryBuilder) => b.custom() },
			{ name: "session_info", makeMeta: (b: EntryBuilder) => b.sessionInfo() },
		])("does not misclassify a clean user turn boundary preceded by $name as a split turn", ({ makeMeta }) => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg(`Turn 1 question ${"a".repeat(200)}`));
			const a1 = b.message(assistantMsg(`Turn 1 answer ${"b".repeat(200)}`));
			const meta = makeMeta(b);
			const u2 = b.message(userMsg(`Turn 2 question ${"c".repeat(200)}`));
			const a2 = b.message(assistantMsg(`Turn 2 answer ${"d".repeat(200)}`));
			const entries: SessionEntry[] = [u1, a1, meta, u2, a2];

			// Keep only Turn 2 (~100 tokens); cut point selects u2 (index 3) and rewinds onto meta (index 2).
			const cut = findCutPoint(entries, 0, entries.length, 80);
			expect(cut.firstKeptEntryIndex).toBe(2);
			expect(cut.isSplitTurn).toBe(false);
			expect(cut.turnStartIndex).toBe(-1);

			const prep = prepareCompaction(entries, { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 80 });
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(false);
			expect(prep!.turnPrefixMessages).toHaveLength(0);
			expect(prep!.messagesToSummarize).toHaveLength(2);
			expect(prep!.firstKeptEntryId).toBe(meta.id);
		});

		it("does not rewind across message-bearing custom_message or branch_summary entries", () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg(`Turn 1 ${"a".repeat(200)}`));
			const a1 = b.message(assistantMsg(`Answer 1 ${"b".repeat(200)}`));
			const cm = b.customMessage("ext_note", "Important injected note");
			const bs = b.branchSummary("Prior branch summary", a1.id);
			const u2 = b.message(userMsg(`Turn 2 ${"c".repeat(200)}`));
			const a2 = b.message(assistantMsg(`Answer 2 ${"d".repeat(200)}`));
			const entries: SessionEntry[] = [u1, a1, cm, bs, u2, a2];

			const cut = findCutPoint(entries, 0, entries.length, 80);
			expect(cut.firstKeptEntryIndex).toBe(4); // stops at u2, does not rewind past bs or cm
			expect(cut.isSplitTurn).toBe(false);
			expect(cut.turnStartIndex).toBe(-1);

			const prep = prepareCompaction(entries, { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 80 });
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(false);
			expect(prep!.firstKeptEntryId).toBe(u2.id);
			expect(prep!.messagesToSummarize).toHaveLength(4);
		});

		it("still detects genuine mid-turn splits when a model_change sits between assistant messages", () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg("Big single turn"));
			const a1 = b.message(assistantMsg(`part 1 ${"x".repeat(4000)}`));
			const mc = b.modelChange();
			const a2 = b.message(assistantMsg(`part 2 ${"y".repeat(4000)}`));
			const entries: SessionEntry[] = [u1, a1, mc, a2];

			const cut = findCutPoint(entries, 0, entries.length, 500);
			expect(cut.firstKeptEntryIndex).toBe(2); // rewinds onto mc before a2
			expect(cut.isSplitTurn).toBe(true);
			expect(cut.turnStartIndex).toBe(0);

			const prep = prepareCompaction(entries, { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 500 });
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(true);
			expect(prep!.messagesToSummarize).toHaveLength(0);
			expect(prep!.turnPrefixMessages).toHaveLength(2);
		});

		it("preserves previousSummary instead of writing 'No prior history.' on a split turn with empty messagesToSummarize", async () => {
			const b = new EntryBuilder();
			const u0 = b.message(userMsg("Old turn 0"));
			const a0 = b.message(assistantMsg("Old answer 0"));
			const u1 = b.message(userMsg("Huge turn 1 after compaction 1"));
			const a1 = b.message(assistantMsg(`Step 1 ${"x".repeat(8000)}`));
			const a2 = b.message(assistantMsg(`Step 2 ${"y".repeat(8000)}`));
			// Compaction 1 summarized [u0, a0] and kept starting from u1.
			const comp1 = b.compaction("## Goal\nShip auth refactor with strict token validation.", u1.id);
			const entries: SessionEntry[] = [u0, a0, u1, a1, comp1, a2];

			const settings: CompactionSettings = { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 1000 };
			const prep = prepareCompaction(entries, settings);
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(true);
			expect(prep!.messagesToSummarize).toHaveLength(0);
			expect(prep!.turnPrefixMessages.length).toBeGreaterThan(0);
			expect(prep!.previousSummary).toBe("## Goal\nShip auth refactor with strict token validation.");

			const completeSimpleFn = vi.fn(async () => fauxAssistantMessage("Turn prefix progress summary"));
			const result = await compact(
				prep!,
				TEST_MODEL,
				"test-key",
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				completeSimpleFn as unknown as Parameters<typeof compact>[10],
			);

			expect(completeSimpleFn).toHaveBeenCalledTimes(1);
			expect(result.summary).toContain("Ship auth refactor with strict token validation.");
			expect(result.summary).not.toContain("No prior history.");
			expect(result.summary).toContain("**Turn Context (split turn):**");
			expect(result.summary).toContain("Turn prefix progress summary");

			// Token estimator must still cover the exact wire call issued by compact().
			const estimated = estimateSummaryRequestTokens(prep!);
			expect(estimated).toBeGreaterThan(0);
		});

		it("still writes 'No prior history.' on a first-ever split turn with no previousSummary", async () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg("First turn ever"));
			const a1 = b.message(assistantMsg(`Step 1 ${"x".repeat(8000)}`));
			const a2 = b.message(assistantMsg(`Step 2 ${"y".repeat(8000)}`));
			const entries: SessionEntry[] = [u1, a1, a2];

			const prep = prepareCompaction(entries, { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 1000 });
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(true);
			expect(prep!.previousSummary).toBeUndefined();
			expect(prep!.messagesToSummarize).toHaveLength(0);

			const completeSimpleFn = vi.fn(async () => fauxAssistantMessage("Prefix only"));
			const result = await compact(
				prep!,
				TEST_MODEL,
				"test-key",
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				completeSimpleFn as unknown as Parameters<typeof compact>[10],
			);

			expect(completeSimpleFn).toHaveBeenCalledTimes(1);
			expect(result.summary).toContain("No prior history.");
			expect(result.summary).toContain("Prefix only");
		});

		it("preserves previousSummary across Compaction #1 -> model_change -> Turn 2 -> Compaction #2 end-to-end", async () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg(`Old turn ${"a".repeat(200)}`));
			const a1 = b.message(assistantMsg(`Old answer ${"b".repeat(200)}`));
			const u2 = b.message(userMsg(`Kept turn ${"c".repeat(200)}`));
			const a2 = b.message(assistantMsg(`Kept answer ${"d".repeat(200)}`));
			const comp1 = b.compaction("Compaction 1 preserved history", u2.id);
			const mc = b.modelChange("openai", "gpt-5");
			const u3 = b.message(userMsg(`New turn ${"e".repeat(200)}`));
			const a3 = b.message(assistantMsg(`New answer ${"f".repeat(200)}`));
			const entries: SessionEntry[] = [u1, a1, u2, a2, comp1, mc, u3, a3];

			const prep = prepareCompaction(entries, { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 80 });
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(false);
			expect(prep!.previousSummary).toBe("Compaction 1 preserved history");
			expect(prep!.messagesToSummarize).toHaveLength(2);
			expect(prep!.turnPrefixMessages).toHaveLength(0);

			let seenPrompt = "";
			const completeSimpleFn = vi.fn(
				async (_model: unknown, context: { messages: Array<{ content: Array<{ text: string }> }> }) => {
					seenPrompt = context.messages[0].content[0].text;
					return fauxAssistantMessage("Updated merged summary");
				},
			);
			const result = await compact(
				prep!,
				TEST_MODEL,
				"test-key",
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				undefined,
				completeSimpleFn as unknown as Parameters<typeof compact>[10],
			);

			expect(seenPrompt).toContain("<previous-summary>");
			expect(seenPrompt).toContain("Compaction 1 preserved history");
			expect(result.summary).toContain("Updated merged summary");
		});
	});

	describe("Medium #19: compact() throws AbortError on stopReason === 'aborted'", () => {
		it("throws AbortError when generateSummary returns stopReason === 'aborted' without signal abort", async () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg(`Turn 1 ${"a".repeat(200)}`));
			const a1 = b.message(assistantMsg(`Answer 1 ${"b".repeat(200)}`));
			const u2 = b.message(userMsg(`Turn 2 ${"c".repeat(200)}`));
			const a2 = b.message(assistantMsg(`Answer 2 ${"d".repeat(200)}`));
			const prep = prepareCompaction([u1, a1, u2, a2], { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 80 });
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(false);

			const completeSimpleFn = vi.fn(async () => abortedAssistantMsg("Upstream aborted"));
			await expect(
				compact(
					prep!,
					TEST_MODEL,
					"test-key",
					undefined,
					undefined,
					undefined,
					undefined,
					undefined,
					undefined,
					undefined,
					completeSimpleFn as unknown as Parameters<typeof compact>[10],
				),
			).rejects.toMatchObject({ name: "AbortError", message: "Upstream aborted" });
		});

		it("throws AbortError when generateTurnPrefixSummary returns stopReason === 'aborted'", async () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg("Split turn"));
			const a1 = b.message(assistantMsg(`Part 1 ${"x".repeat(8000)}`));
			const a2 = b.message(assistantMsg(`Part 2 ${"y".repeat(8000)}`));
			const prep = prepareCompaction([u1, a1, a2], { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 1000 });
			expect(prep).toBeDefined();
			expect(prep!.isSplitTurn).toBe(true);

			const completeSimpleFn = vi.fn(async () => abortedAssistantMsg("Prefix aborted"));
			await expect(
				compact(
					prep!,
					TEST_MODEL,
					"test-key",
					undefined,
					undefined,
					undefined,
					undefined,
					undefined,
					undefined,
					undefined,
					completeSimpleFn as unknown as Parameters<typeof compact>[10],
				),
			).rejects.toMatchObject({ name: "AbortError", message: "Prefix aborted" });
		});

		it("throws AbortError when AbortSignal aborts during retry inside compact()", async () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg(`Turn 1 ${"a".repeat(200)}`));
			const a1 = b.message(assistantMsg(`Answer 1 ${"b".repeat(200)}`));
			const u2 = b.message(userMsg(`Turn 2 ${"c".repeat(200)}`));
			const a2 = b.message(assistantMsg(`Answer 2 ${"d".repeat(200)}`));
			const prep = prepareCompaction([u1, a1, u2, a2], { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 80 });
			expect(prep).toBeDefined();

			const controller = new AbortController();
			const completeSimpleFn = vi.fn(async () => {
				controller.abort();
				return {
					...abortedAssistantMsg("Transient error"),
					stopReason: "error" as const,
				};
			});

			await expect(
				compact(
					prep!,
					TEST_MODEL,
					"test-key",
					undefined,
					undefined,
					controller.signal,
					undefined,
					undefined,
					{ enabled: true, maxRetries: 2, baseDelayMs: 10, maxRetryDelayMs: 100 },
					undefined,
					completeSimpleFn as unknown as Parameters<typeof compact>[10],
				),
			).rejects.toMatchObject({ name: "AbortError" });
		});

		it("throws AbortError without calling completeSimpleFn when signal is already aborted", async () => {
			const b = new EntryBuilder();
			const u1 = b.message(userMsg(`Turn 1 ${"a".repeat(200)}`));
			const a1 = b.message(assistantMsg(`Answer 1 ${"b".repeat(200)}`));
			const u2 = b.message(userMsg(`Turn 2 ${"c".repeat(200)}`));
			const a2 = b.message(assistantMsg(`Answer 2 ${"d".repeat(200)}`));
			const prep = prepareCompaction([u1, a1, u2, a2], { ...DEFAULT_COMPACTION_SETTINGS, keepRecentTokens: 80 });
			expect(prep).toBeDefined();

			const controller = new AbortController();
			controller.abort();
			const completeSimpleFn = vi.fn(async () => fauxAssistantMessage("should never run"));

			await expect(
				compact(
					prep!,
					TEST_MODEL,
					"test-key",
					undefined,
					undefined,
					controller.signal,
					undefined,
					undefined,
					undefined,
					undefined,
					completeSimpleFn as unknown as Parameters<typeof compact>[10],
				),
			).rejects.toMatchObject({ name: "AbortError" });
			expect(completeSimpleFn).not.toHaveBeenCalled();
		});
	});
});
