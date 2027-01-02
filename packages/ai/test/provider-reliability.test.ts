import type { ResponseStreamEvent } from "openai/resources/responses/responses.js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const sdkMocks = vi.hoisted(() => ({
	googleConstructorCalls: [] as Array<Record<string, unknown>>,
	googleStreamParams: [] as Array<Record<string, unknown>>,
	googleStreamFactory: null as null | ((params: Record<string, unknown>) => AsyncIterable<Record<string, unknown>>),
	bedrockConstructorCalls: [] as Array<Record<string, unknown>>,
	bedrockSendCalls: [] as Array<{ command: { input: unknown }; options: unknown }>,
	bedrockSendImpl: null as
		| null
		| ((
				command: { input: unknown },
				options: unknown,
		  ) => Promise<{
				$metadata: { requestId?: string; httpStatusCode?: number };
				stream: AsyncIterable<Record<string, unknown>>;
		  }>),
	mistralStreamCalls: [] as Array<{ payload: unknown; requestOptions: unknown }>,
	mistralStreamImpl: null as
		| null
		| ((payload: unknown, requestOptions: unknown) => Promise<AsyncIterable<Record<string, unknown>>>),
}));

vi.mock("@google/genai", () => {
	class GoogleGenAI {
		models = {
			generateContentStream: async (params: Record<string, unknown>) => {
				sdkMocks.googleStreamParams.push(params);
				if (!sdkMocks.googleStreamFactory) {
					throw new Error("googleStreamFactory not configured");
				}
				return sdkMocks.googleStreamFactory(params);
			},
		};

		constructor(config: Record<string, unknown>) {
			sdkMocks.googleConstructorCalls.push(config);
		}
	}

	return {
		GoogleGenAI,
		ResourceScope: { COLLECTION: "COLLECTION" },
		FinishReason: {
			STOP: "STOP",
			MAX_TOKENS: "MAX_TOKENS",
			BLOCKLIST: "BLOCKLIST",
			PROHIBITED_CONTENT: "PROHIBITED_CONTENT",
			SPII: "SPII",
			RECITATION: "RECITATION",
			MODEL_ARMOR: "MODEL_ARMOR",
			SAFETY: "SAFETY",
			IMAGE_SAFETY: "IMAGE_SAFETY",
			IMAGE_PROHIBITED_CONTENT: "IMAGE_PROHIBITED_CONTENT",
			IMAGE_RECITATION: "IMAGE_RECITATION",
			IMAGE_OTHER: "IMAGE_OTHER",
			FINISH_REASON_UNSPECIFIED: "FINISH_REASON_UNSPECIFIED",
			OTHER: "OTHER",
			LANGUAGE: "LANGUAGE",
			MALFORMED_FUNCTION_CALL: "MALFORMED_FUNCTION_CALL",
			UNEXPECTED_TOOL_CALL: "UNEXPECTED_TOOL_CALL",
			NO_IMAGE: "NO_IMAGE",
		},
		FunctionCallingConfigMode: {
			AUTO: "AUTO",
			NONE: "NONE",
			ANY: "ANY",
		},
		ThinkingLevel: {
			THINKING_LEVEL_UNSPECIFIED: "THINKING_LEVEL_UNSPECIFIED",
			MINIMAL: "MINIMAL",
			LOW: "LOW",
			MEDIUM: "MEDIUM",
			HIGH: "HIGH",
		},
	};
});

vi.mock("@aws-sdk/client-bedrock-runtime", () => {
	class BedrockRuntimeServiceException extends Error {}

	class BedrockRuntimeClient {
		constructor(config: Record<string, unknown>) {
			sdkMocks.bedrockConstructorCalls.push(config);
		}

		async send(command: { input: unknown }, options: unknown) {
			sdkMocks.bedrockSendCalls.push({ command, options });
			if (!sdkMocks.bedrockSendImpl) {
				throw new Error("bedrockSendImpl not configured");
			}
			return sdkMocks.bedrockSendImpl(command, options);
		}
	}

	class ConverseStreamCommand {
		readonly input: unknown;
		constructor(input: unknown) {
			this.input = input;
		}
	}

	return {
		BedrockRuntimeClient,
		BedrockRuntimeServiceException,
		ConverseStreamCommand,
		StopReason: {
			END_TURN: "end_turn",
			STOP_SEQUENCE: "stop_sequence",
			MAX_TOKENS: "max_tokens",
			MODEL_CONTEXT_WINDOW_EXCEEDED: "model_context_window_exceeded",
			TOOL_USE: "tool_use",
		},
		CachePointType: { DEFAULT: "default" },
		CacheTTL: { ONE_HOUR: "ONE_HOUR" },
		ConversationRole: { ASSISTANT: "assistant", USER: "user" },
		ImageFormat: { JPEG: "jpeg", PNG: "png", GIF: "gif", WEBP: "webp" },
		ToolResultStatus: { ERROR: "error", SUCCESS: "success" },
	};
});

vi.mock("@mistralai/mistralai", () => {
	class Mistral {
		chat = {
			stream: async (payload: unknown, requestOptions: unknown) => {
				sdkMocks.mistralStreamCalls.push({ payload, requestOptions });
				if (!sdkMocks.mistralStreamImpl) {
					throw new Error("mistralStreamImpl not configured");
				}
				return sdkMocks.mistralStreamImpl(payload, requestOptions);
			},
		};
	}

	return { Mistral };
});

import { streamBedrock } from "../src/providers/amazon-bedrock.js";
import { streamAnthropic } from "../src/providers/anthropic.js";
import { streamGoogle } from "../src/providers/google.js";
import { streamGoogleVertex } from "../src/providers/google-vertex.js";
import { streamMistral } from "../src/providers/mistral.js";
import {
	closeOpenAICodexWebSocketSessions,
	resetOpenAICodexWebSocketDebugStats,
	streamOpenAICodexResponses,
} from "../src/providers/openai-codex-responses.js";
import { streamOpenAICompletions } from "../src/providers/openai-completions.js";
import { streamOpenAIResponses } from "../src/providers/openai-responses.js";
import { processResponsesStream } from "../src/providers/openai-responses-shared.js";
import type { AssistantMessage, Context, Model, ThinkingContent, ToolCall } from "../src/types.js";
import { decodeBase64Url } from "../src/utils/base64url.js";
import { AssistantMessageEventStream } from "../src/utils/event-stream.js";
import { StreamFailureError } from "../src/utils/stream-failure.js";
import { createTimeoutAbortController, iterateWithSignal, readStreamChunkWithSignal } from "../src/utils/timeout.js";
import { getFixtureModel } from "./fixture-models.js";

const originalFetch = global.fetch;
const originalWebSocket = globalThis.WebSocket;

const emptyUsage = {
	input: 0,
	output: 0,
	cacheRead: 0,
	cacheWrite: 0,
	totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};

const baseContext: Context = {
	messages: [{ role: "user", content: "Hello", timestamp: 1 }],
};

function makeJwtWithBase64UrlChars(accountId: string): string {
	// Include bytes whose standard Base64 encoding contains '+' and '/' (so Base64URL has '-' and '_')
	// and omit padding '='.
	const payloadObj = {
		"https://api.openai.com/auth": { chatgpt_account_id: accountId },
		note: "subjects?_d=1>>???>",
	};
	const payload = Buffer.from(JSON.stringify(payloadObj), "utf8").toString("base64url");
	expect(payload.includes("-") || payload.includes("_")).toBe(true);
	expect(payload.includes("=")).toBe(false);
	return `eyJhbGciOiJSUzI1NiJ9.${payload}.sig_part-1`;
}

beforeEach(() => {
	sdkMocks.googleConstructorCalls.length = 0;
	sdkMocks.googleStreamParams.length = 0;
	sdkMocks.googleStreamFactory = null;
	sdkMocks.bedrockConstructorCalls.length = 0;
	sdkMocks.bedrockSendCalls.length = 0;
	sdkMocks.bedrockSendImpl = null;
	sdkMocks.mistralStreamCalls.length = 0;
	sdkMocks.mistralStreamImpl = null;
});

afterEach(() => {
	closeOpenAICodexWebSocketSessions();
	resetOpenAICodexWebSocketDebugStats();
	global.fetch = originalFetch;
	globalThis.WebSocket = originalWebSocket;
	vi.useRealTimers();
	vi.restoreAllMocks();
});

describe("decodeBase64Url (#5)", () => {
	it("decodes Base64URL strings containing - and _ without padding and UTF-8 bytes", () => {
		const raw = JSON.stringify({
			"https://api.openai.com/auth": { chatgpt_account_id: "acct_é_>>??" },
			pad1: "ab",
			pad2: "a",
		});
		const encoded = Buffer.from(raw, "utf8").toString("base64url");
		expect(encoded.includes("-") || encoded.includes("_")).toBe(true);
		expect(decodeBase64Url(encoded)).toBe(raw);
	});

	it("rejects invalid Base64URL length (length % 4 === 1)", () => {
		expect(() => decodeBase64Url("abcde")).toThrow("Invalid Base64URL string length");
	});
});

describe("timeout helpers (#6)", () => {
	it("fires timeout error on stalled iterateWithSignal and resets inactivity timer on chunks", async () => {
		vi.useFakeTimers();

		const timeout = createTimeoutAbortController(undefined, 100);
		let nextCount = 0;
		let resolveFirst: ((value: IteratorResult<string>) => void) | undefined;
		let returnCalled = false;

		const stalledIterable: AsyncIterable<string> = {
			[Symbol.asyncIterator]() {
				return {
					next() {
						nextCount += 1;
						if (nextCount === 1) {
							return new Promise<IteratorResult<string>>((resolve) => {
								resolveFirst = resolve;
							});
						}
						// Second chunk stalls forever.
						return new Promise<IteratorResult<string>>(() => {});
					},
					return() {
						returnCalled = true;
						// Deliberately unresolved to verify iterateWithSignal does not hang awaiting return() on abort.
						return new Promise<IteratorResult<string>>(() => {});
					},
				};
			},
		};

		const received: string[] = [];
		const iterPromise = (async () => {
			for await (const chunk of iterateWithSignal(stalledIterable, timeout.signal, () => timeout.reset())) {
				received.push(chunk);
			}
		})();
		// Attach handler before advancing fake timers so rejection is always observed.
		const settled = iterPromise.then(
			() => ({ ok: true as const }),
			(error: unknown) => ({ ok: false as const, error }),
		);

		// Advance 60ms (< 100ms), deliver chunk 1 (resets timer), advance another 60ms (total 120ms, still < 100ms idle).
		await vi.advanceTimersByTimeAsync(60);
		resolveFirst?.({ value: "chunk-1", done: false });
		await vi.advanceTimersByTimeAsync(60);
		expect(received).toEqual(["chunk-1"]);
		expect(timeout.didTimeout()).toBe(false);

		// Advance past 100ms inactivity after chunk 1 -> must abort cleanly without hanging on iterator.return().
		await vi.advanceTimersByTimeAsync(50);
		const outcome = await settled;
		timeout.clear();

		expect(outcome.ok).toBe(false);
		if (!outcome.ok) {
			expect(String(outcome.error)).toContain("Request timed out after 100ms");
		}
		expect(timeout.didTimeout()).toBe(true);
		expect(returnCalled).toBe(true);
	});

	it("distinguishes caller abort from timeout expiry and aborts stalled reader.read()", async () => {
		vi.useFakeTimers();
		const caller = new AbortController();
		const timeout = createTimeoutAbortController(caller.signal, 1000);

		const stalledStream = new ReadableStream<Uint8Array>({
			start() {
				// Never enqueues or closes.
			},
		});
		const reader = stalledStream.getReader();

		const readPromise = readStreamChunkWithSignal(reader, timeout.signal);
		const settled = readPromise.then(
			() => ({ ok: true as const }),
			(error: unknown) => ({ ok: false as const, error }),
		);

		caller.abort(new Error("User cancelled"));
		const outcome = await settled;
		timeout.clear();
		reader.releaseLock();

		expect(outcome.ok).toBe(false);
		if (!outcome.ok) {
			expect(String(outcome.error)).toContain("User cancelled");
		}
		expect(timeout.didTimeout()).toBe(false);
	});
});

describe("Google & Google Vertex stopReason preservation (#8), truncation (#3), and timeoutMs (#6)", () => {
	const vertexModel = getFixtureModel<"google-vertex">("google-vertex", "gemini-2.5-flash-lite");
	const googleModel: Model<"google-generative-ai"> = {
		...vertexModel,
		api: "google-generative-ai",
		provider: "google",
		baseUrl: "https://generativelanguage.googleapis.com/v1beta",
	};

	it.each([
		{ finishReason: "MAX_TOKENS", expectedStopReason: "length" },
		{ finishReason: "SAFETY", expectedStopReason: "error" },
		{ finishReason: "STOP", expectedStopReason: "toolUse" },
	])(
		"Google preserves stopReason=$expectedStopReason for finishReason=$finishReason even when toolCall is present (#8)",
		async ({ finishReason, expectedStopReason }) => {
			sdkMocks.googleStreamFactory = () =>
				(async function* () {
					yield {
						candidates: [
							{
								content: {
									parts: [{ functionCall: { name: "read", args: { path: "a.ts" } } }],
								},
								finishReason,
							},
						],
						usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
					};
				})();

			const result = await streamGoogle(googleModel, baseContext, { apiKey: "fake-key" }).result();
			expect(result.stopReason).toBe(expectedStopReason);
		},
	);

	it("Google Vertex preserves length/error stopReason when toolCall is present (#8) and uses abortSignal for timeoutMs (#6)", async () => {
		sdkMocks.googleStreamFactory = () =>
			(async function* () {
				yield {
					candidates: [
						{
							content: {
								parts: [{ functionCall: { name: "read", args: { path: "a.ts" } } }],
							},
							finishReason: "MAX_TOKENS",
						},
					],
					usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
				};
			})();

		const result = await streamGoogleVertex(vertexModel, baseContext, {
			apiKey: "fake-key",
			timeoutMs: 4500,
		}).result();

		expect(result.stopReason).toBe("length");
		// Do not pass SDK wall-clock httpOptions.timeout; rely on inactivity-reset abortSignal instead.
		expect(
			(sdkMocks.googleConstructorCalls[0]?.httpOptions as Record<string, unknown> | undefined)?.timeout,
		).toBeUndefined();
		expect(
			(sdkMocks.googleStreamParams[0]?.config as { abortSignal?: unknown } | undefined)?.abortSignal,
		).toBeInstanceOf(AbortSignal);
	});

	it("Google & Google Vertex fail with error when stream ends without finishReason (#3)", async () => {
		sdkMocks.googleStreamFactory = () =>
			(async function* () {
				yield {
					candidates: [{ content: { parts: [{ text: "partial response" }] } }],
				};
			})();

		const googleResult = await streamGoogle(googleModel, baseContext, {
			apiKey: "fake-key",
			timeoutMs: 3200,
		}).result();
		expect(googleResult.stopReason).toBe("error");
		expect(googleResult.errorMessage).toContain("finishReason");
		expect(
			(sdkMocks.googleConstructorCalls[0]?.httpOptions as Record<string, unknown> | undefined)?.timeout,
		).toBeUndefined();
		expect(
			(sdkMocks.googleStreamParams[0]?.config as { abortSignal?: unknown } | undefined)?.abortSignal,
		).toBeInstanceOf(AbortSignal);

		const vertexResult = await streamGoogleVertex(vertexModel, baseContext, { apiKey: "fake-key" }).result();
		expect(vertexResult.stopReason).toBe("error");
		expect(vertexResult.errorMessage).toContain("finishReason");
	});

	it("Google and Google Vertex abort stalled streams when timeoutMs expires (#6)", async () => {
		vi.useFakeTimers();
		sdkMocks.googleStreamFactory = () => ({
			[Symbol.asyncIterator]() {
				return {
					next: () => new Promise(() => {}),
				};
			},
		});

		const googlePromise = streamGoogle(googleModel, baseContext, {
			apiKey: "fake-key",
			timeoutMs: 50,
		}).result();
		await vi.advanceTimersByTimeAsync(60);
		const googleResult = await googlePromise;
		expect(googleResult.stopReason).toBe("error");
		expect(googleResult.errorMessage).toContain("Request timed out after 50ms");

		const vertexPromise = streamGoogleVertex(vertexModel, baseContext, {
			apiKey: "fake-key",
			timeoutMs: 45,
		}).result();
		await vi.advanceTimersByTimeAsync(55);
		const vertexResult = await vertexPromise;
		expect(vertexResult.stopReason).toBe("error");
		expect(vertexResult.errorMessage).toContain("Request timed out after 45ms");
	});
});

describe("Amazon Bedrock truncation (#3), timeoutMs (#6), redacted & signed empty thinking (#9)", () => {
	const bedrockClaudeModel = getFixtureModel<"bedrock-converse-stream">(
		"amazon-bedrock",
		"us.anthropic.claude-sonnet-4-5-20250929-v1:0",
	);

	it("captures multi-chunk redactedContent and replays both redacted and signed empty thinking blocks (#9)", async () => {
		const chunk1 = new Uint8Array([1, 2, 3]);
		const chunk2 = new Uint8Array([4, 5, 6]);
		const expectedBytes = new Uint8Array([1, 2, 3, 4, 5, 6]);

		sdkMocks.bedrockSendImpl = async () => ({
			$metadata: { requestId: "req_bedrock_1", httpStatusCode: 200 },
			stream: (async function* () {
				yield { messageStart: { role: "assistant" } };
				yield {
					contentBlockDelta: { contentBlockIndex: 0, delta: { reasoningContent: { redactedContent: chunk1 } } },
				};
				yield {
					contentBlockDelta: { contentBlockIndex: 0, delta: { reasoningContent: { redactedContent: chunk2 } } },
				};
				yield { contentBlockStop: { contentBlockIndex: 0 } };
				yield { contentBlockDelta: { contentBlockIndex: 1, delta: { text: "Answer" } } };
				yield { contentBlockStop: { contentBlockIndex: 1 } };
				yield { messageStop: { stopReason: "end_turn" } };
			})(),
		});

		const firstResult = await streamBedrock(bedrockClaudeModel, baseContext, {
			region: "us-east-1",
			timeoutMs: 6000,
		}).result();

		expect(firstResult.stopReason).toBe("stop");
		expect(
			(sdkMocks.bedrockSendCalls[0]?.options as { abortSignal?: unknown } | undefined)?.abortSignal,
		).toBeInstanceOf(AbortSignal);
		expect(
			(sdkMocks.bedrockSendCalls[0]?.options as Record<string, unknown> | undefined)?.requestTimeout,
		).toBeUndefined();
		const thinkingBlock = firstResult.content.find((b): b is ThinkingContent => b.type === "thinking");
		expect(thinkingBlock?.redacted).toBe(true);
		expect(thinkingBlock?.thinkingSignature).toBe(Buffer.from(expectedBytes).toString("base64"));

		// Replay both the redacted block AND a signed empty thinking block (thinkingDisplay: "omitted").
		const replayContext: Context = {
			messages: [
				{ role: "user", content: "Turn 1", timestamp: 1 },
				{
					...firstResult,
					content: [
						thinkingBlock!,
						{ type: "thinking", thinking: "", thinkingSignature: "sig_bedrock_omitted" },
						{ type: "text", text: "Answer" },
					],
				},
				{ role: "user", content: "Turn 2", timestamp: 3 },
			],
		};

		await streamBedrock(bedrockClaudeModel, replayContext, { region: "us-east-1" }).result();
		const replayInput = sdkMocks.bedrockSendCalls[1]?.command.input as {
			messages: Array<{ role: string; content: Array<Record<string, unknown>> }>;
		};
		const assistantTurn = replayInput.messages.find((m) => m.role === "assistant");
		expect(assistantTurn?.content).toHaveLength(3);
		expect(assistantTurn?.content[0]).toEqual({
			reasoningContent: { redactedContent: expectedBytes },
		});
		expect(assistantTurn?.content[1]).toEqual({
			reasoningContent: { reasoningText: { text: "", signature: "sig_bedrock_omitted" } },
		});
		expect(assistantTurn?.content[2]).toEqual({ text: "Answer" });
	});

	it("fails with error when Bedrock stream ends before messageStop (#3)", async () => {
		sdkMocks.bedrockSendImpl = async () => ({
			$metadata: { requestId: "req_bedrock_trunc", httpStatusCode: 200 },
			stream: (async function* () {
				yield { messageStart: { role: "assistant" } };
				yield { contentBlockDelta: { contentBlockIndex: 0, delta: { text: "cut off" } } };
			})(),
		});

		const result = await streamBedrock(bedrockClaudeModel, baseContext, { region: "us-east-1" }).result();
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("messageStop");
	});

	it("aborts a stalled Bedrock stream when timeoutMs expires (#6)", async () => {
		vi.useFakeTimers();
		sdkMocks.bedrockSendImpl = async () => ({
			$metadata: { requestId: "req_bedrock_stall", httpStatusCode: 200 },
			stream: {
				[Symbol.asyncIterator]() {
					return { next: () => new Promise(() => {}) };
				},
			},
		});

		const resultPromise = streamBedrock(bedrockClaudeModel, baseContext, {
			region: "us-east-1",
			timeoutMs: 45,
		}).result();
		await vi.advanceTimersByTimeAsync(55);
		const result = await resultPromise;
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("Request timed out after 45ms");
	});
});

describe("Mistral truncation (#3) and timeoutMs (#6)", () => {
	const mistralModel = getFixtureModel<"mistral-conversations">("mistral", "mistral-small-2603");

	it("fails with error when Mistral stream ends without finishReason (#3) and forwards timeoutMs (#6)", async () => {
		sdkMocks.mistralStreamImpl = async () =>
			(async function* () {
				yield {
					data: {
						id: "chat_1",
						choices: [{ index: 0, delta: { content: "halfway" }, finishReason: null }],
					},
				};
			})();

		const result = await streamMistral(mistralModel, baseContext, {
			apiKey: "fake-key",
			timeoutMs: 2500,
		}).result();

		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("finishReason");
		expect(
			(sdkMocks.mistralStreamCalls[0]?.requestOptions as { signal?: unknown } | undefined)?.signal,
		).toBeInstanceOf(AbortSignal);
		expect(
			(sdkMocks.mistralStreamCalls[0]?.requestOptions as Record<string, unknown> | undefined)?.timeoutMs,
		).toBeUndefined();
	});

	it("aborts a stalled Mistral stream when timeoutMs expires (#6)", async () => {
		vi.useFakeTimers();
		sdkMocks.mistralStreamImpl = async () => ({
			[Symbol.asyncIterator]() {
				return { next: () => new Promise(() => {}) };
			},
		});

		const resultPromise = streamMistral(mistralModel, baseContext, {
			apiKey: "fake-key",
			timeoutMs: 40,
		}).result();

		await vi.advanceTimersByTimeAsync(50);
		const result = await resultPromise;
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("Request timed out after 40ms");
	});
});

describe("OpenAI Completions parallel index-0 tool calls (#10) and truncation (#3)", () => {
	const completionsModel: Model<"openai-completions"> = {
		...getFixtureModel<"openai-completions">("openai", "gpt-4o-mini"),
		api: "openai-completions",
		baseUrl: "http://completions.test/v1",
	};

	function stubCompletionsSse(chunks: Array<Record<string, unknown>>): void {
		const body = `${chunks.map((c) => `data: ${JSON.stringify(c)}`).join("\n\n")}\n\ndata: [DONE]\n\n`;
		global.fetch = vi.fn(
			async () => new Response(body, { status: 200, headers: { "content-type": "text/event-stream" } }),
		) as typeof fetch;
	}

	it("splits distinct parallel tool calls that reuse index 0 while keeping mutated-id continuations (#10)", async () => {
		stubCompletionsSse([
			{
				id: "chatcmpl_1",
				object: "chat.completion.chunk",
				created: 1,
				model: completionsModel.id,
				choices: [
					{
						index: 0,
						delta: {
							tool_calls: [
								{ index: 0, id: "call_1", type: "function", function: { name: "read", arguments: '{"path":' } },
							],
						},
						finish_reason: null,
					},
				],
			},
			// Continuation chunk with mutated id and no function.name must stay attached to call_1.
			{
				id: "chatcmpl_1",
				object: "chat.completion.chunk",
				created: 1,
				model: completionsModel.id,
				choices: [
					{
						index: 0,
						delta: {
							tool_calls: [
								{ index: 0, id: "call_1_mutated", type: "function", function: { arguments: '"a.ts"}' } },
							],
						},
						finish_reason: null,
					},
				],
			},
			// Distinct second tool call reusing index 0 with new id and function.name must become a separate block.
			{
				id: "chatcmpl_1",
				object: "chat.completion.chunk",
				created: 1,
				model: completionsModel.id,
				choices: [
					{
						index: 0,
						delta: {
							tool_calls: [
								{
									index: 0,
									id: "call_2",
									type: "function",
									function: { name: "write", arguments: '{"path":"b.ts"}' },
								},
							],
						},
						finish_reason: null,
					},
				],
			},
			{
				id: "chatcmpl_1",
				object: "chat.completion.chunk",
				created: 1,
				model: completionsModel.id,
				choices: [{ index: 0, delta: {}, finish_reason: "tool_calls" }],
			},
		]);

		const result = await streamOpenAICompletions(completionsModel, baseContext, { apiKey: "fake-key" }).result();
		expect(result.stopReason).toBe("toolUse");
		const toolCalls = result.content.filter((b): b is ToolCall => b.type === "toolCall");
		expect(toolCalls).toHaveLength(2);
		expect(toolCalls[0]).toMatchObject({ id: "call_1", name: "read", arguments: { path: "a.ts" } });
		expect(toolCalls[1]).toMatchObject({ id: "call_2", name: "write", arguments: { path: "b.ts" } });
	});

	it("fails with error when OpenAI Completions stream ends without finish_reason (#3)", async () => {
		stubCompletionsSse([
			{
				id: "chatcmpl_trunc",
				object: "chat.completion.chunk",
				created: 1,
				model: completionsModel.id,
				choices: [{ index: 0, delta: { content: "truncated" }, finish_reason: null }],
			},
		]);

		const result = await streamOpenAICompletions(completionsModel, baseContext, { apiKey: "fake-key" }).result();
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("finish_reason");
	});
});

describe("OpenAI Responses shared stream reliability (#3 & #16)", () => {
	const responsesModel = getFixtureModel<"openai-responses">("openai", "gpt-5.4");

	function makeOutput(): AssistantMessage {
		return {
			role: "assistant",
			content: [],
			api: responsesModel.api,
			provider: responsesModel.provider,
			model: responsesModel.id,
			usage: { ...emptyUsage, cost: { ...emptyUsage.cost } },
			stopReason: "stop",
			timestamp: 1,
		};
	}

	it("throws StreamFailureError when stream ends without a terminal response event (#3)", async () => {
		async function* events(): AsyncIterable<ResponseStreamEvent> {
			yield {
				type: "response.output_item.added",
				item: { type: "message", id: "msg_1", role: "assistant", status: "in_progress", content: [] },
			} as unknown as ResponseStreamEvent;
			yield { type: "response.output_text.delta", delta: "cut off" } as ResponseStreamEvent;
		}

		await expect(
			processResponsesStream(events(), makeOutput(), new AssistantMessageEventStream(), responsesModel),
		).rejects.toThrow(StreamFailureError);
	});

	it("captures function_call delivered only in response.output_item.done without output_item.added (#16)", async () => {
		async function* events(): AsyncIterable<ResponseStreamEvent> {
			yield {
				type: "response.output_item.done",
				item: {
					type: "function_call",
					id: "fc_only_done",
					call_id: "call_only_done",
					name: "read",
					arguments: '{"path":"README.md"}',
				},
			} as ResponseStreamEvent;
			yield {
				type: "response.completed",
				response: { status: "completed", usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } },
			} as ResponseStreamEvent;
		}

		const output = makeOutput();
		const stream = new AssistantMessageEventStream();
		const emittedTypes: Array<{ type: string; contentIndex?: number }> = [];
		const drain = (async () => {
			for await (const ev of stream) {
				emittedTypes.push({ type: ev.type, contentIndex: "contentIndex" in ev ? ev.contentIndex : undefined });
			}
		})();

		await processResponsesStream(events(), output, stream, responsesModel);
		stream.end(output);
		await drain;

		expect(output.stopReason).toBe("toolUse");
		expect(output.content).toHaveLength(1);
		expect(output.content[0]).toMatchObject({
			type: "toolCall",
			id: "call_only_done|fc_only_done",
			name: "read",
			arguments: { path: "README.md" },
		});
		expect(emittedTypes).toEqual([
			{ type: "toolcall_start", contentIndex: 0 },
			{ type: "toolcall_end", contentIndex: 0 },
		]);
	});

	it("maps response.incomplete content_filter to stopReason error and max_output_tokens to length (#16)", async () => {
		async function* contentFilterEvents(): AsyncIterable<ResponseStreamEvent> {
			yield {
				type: "response.incomplete",
				response: {
					status: "incomplete",
					incomplete_details: { reason: "content_filter" },
					usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 },
				},
			} as ResponseStreamEvent;
		}

		const filteredOut = makeOutput();
		await processResponsesStream(
			contentFilterEvents(),
			filteredOut,
			new AssistantMessageEventStream(),
			responsesModel,
		);
		expect(filteredOut.stopReason).toBe("error");
		expect(filteredOut.stopReasonRaw).toBe("content_filter");

		async function* maxTokensEvents(): AsyncIterable<ResponseStreamEvent> {
			yield {
				type: "response.incomplete",
				response: {
					status: "incomplete",
					incomplete_details: { reason: "max_output_tokens" },
					usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 },
				},
			} as ResponseStreamEvent;
		}

		const lengthOut = makeOutput();
		await processResponsesStream(maxTokensEvents(), lengthOut, new AssistantMessageEventStream(), responsesModel);
		expect(lengthOut.stopReason).toBe("length");
	});
});

describe("OpenAI Codex SSE, Base64URL JWT, usage_not_included, timeoutMs, and WebSocket reliability (#5, #6, #7, #12, #13)", () => {
	const codexModel: Model<"openai-codex-responses"> = {
		...getFixtureModel<"openai-codex-responses">("openai-codex", "gpt-5.4"),
		baseUrl: "https://chatgpt.com/backend-api",
	};

	it("decodes Base64URL JWTs with - and _ (#5) and parses CRLF + EOF-unterminated Codex SSE (#12)", async () => {
		const token = makeJwtWithBase64UrlChars("acc_b64url_test");
		const sseEvents = [
			`data: ${JSON.stringify({
				type: "response.output_item.added",
				item: { type: "message", id: "msg_1", role: "assistant", status: "in_progress", content: [] },
			})}`,
			`data: ${JSON.stringify({ type: "response.content_part.added", part: { type: "output_text", text: "" } })}`,
			`data: ${JSON.stringify({ type: "response.output_text.delta", delta: "CRLF OK" })}`,
			`data: ${JSON.stringify({
				type: "response.output_item.done",
				item: {
					type: "message",
					id: "msg_1",
					role: "assistant",
					status: "completed",
					content: [{ type: "output_text", text: "CRLF OK" }],
				},
			})}`,
			// Final event intentionally has NO trailing newline or blank line at EOF.
			`data: ${JSON.stringify({
				type: "response.completed",
				response: {
					status: "completed",
					usage: {
						input_tokens: 2,
						output_tokens: 2,
						total_tokens: 4,
						input_tokens_details: { cached_tokens: 0 },
					},
				},
			})}`,
		].join("\r\n\r\n");

		// Split across chunks right between \r and \n.
		const splitIdx = sseEvents.indexOf("\r\n") + 1;
		const encoder = new TextEncoder();
		const body = new ReadableStream<Uint8Array>({
			start(controller) {
				controller.enqueue(encoder.encode(sseEvents.slice(0, splitIdx)));
				controller.enqueue(encoder.encode(sseEvents.slice(splitIdx)));
				controller.close();
			},
		});

		let seenAccountHeader: string | null = null;
		global.fetch = vi.fn(async (_url: string | URL, init?: RequestInit) => {
			seenAccountHeader = new Headers(init?.headers).get("chatgpt-account-id");
			return new Response(body, { status: 200, headers: { "content-type": "text/event-stream" } });
		}) as typeof fetch;

		const result = await streamOpenAICodexResponses(codexModel, baseContext, {
			apiKey: token,
			transport: "sse",
		}).result();

		expect(seenAccountHeader).toBe("acc_b64url_test");
		expect(result.stopReason).toBe("stop");
		expect(result.content).toMatchObject([{ type: "text", text: "CRLF OK" }]);
	});

	it("preserves server message and classifies usage_not_included 403 as permission (#7)", async () => {
		const token = makeJwtWithBase64UrlChars("acc_plan_test");
		global.fetch = vi.fn(
			async () =>
				new Response(
					JSON.stringify({
						error: {
							code: "usage_not_included",
							message: "Codex is not included in your current plan.",
						},
					}),
					{ status: 403, headers: { "content-type": "application/json" } },
				),
		) as typeof fetch;

		const result = await streamOpenAICodexResponses(codexModel, baseContext, {
			apiKey: token,
			transport: "sse",
		}).result();

		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("Codex is not included in your current plan.");
		expect(result.errorMessage).not.toContain("You have hit your ChatGPT usage limit");
		expect(result.diagnostics?.[0]).toMatchObject({
			type: "provider_stream_failure",
			details: { kind: "permission", status: 403, providerErrorType: "usage_not_included" },
		});
	});

	it("aborts stalled Codex SSE streams when timeoutMs expires (#6)", async () => {
		vi.useFakeTimers();
		const token = makeJwtWithBase64UrlChars("acc_timeout_sse");
		const stalledBody = new ReadableStream<Uint8Array>({
			start() {
				// Never emits chunks.
			},
		});
		global.fetch = vi.fn(async () => new Response(stalledBody, { status: 200 })) as typeof fetch;

		const resultPromise = streamOpenAICodexResponses(codexModel, baseContext, {
			apiKey: token,
			transport: "sse",
			timeoutMs: 60,
		}).result();

		await vi.advanceTimersByTimeAsync(75);
		const result = await resultPromise;
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("Request timed out after 60ms");
	});

	it("rejects pre-aborted WebSocket requests without constructing a socket (#13)", async () => {
		const token = makeJwtWithBase64UrlChars("acc_ws_preabort");
		const wsCtorSpy = vi.fn();
		globalThis.WebSocket = class FakeWs {
			constructor() {
				wsCtorSpy();
			}
		} as unknown as typeof WebSocket;

		const controller = new AbortController();
		controller.abort();

		const result = await streamOpenAICodexResponses(codexModel, baseContext, {
			apiKey: token,
			transport: "websocket",
			signal: controller.signal,
		}).result();

		expect(result.stopReason).toBe("aborted");
		expect(wsCtorSpy).not.toHaveBeenCalled();
	});

	it("serializes async Blob WebSocket frames in order, unrefs idle timer, and isolates concurrent session sockets (#13)", async () => {
		const token = makeJwtWithBase64UrlChars("acc_ws_blob");
		const createdSockets: MockSocket[] = [];
		let resolveBothReady!: () => void;
		const bothReadyPromise = new Promise<void>((resolve) => {
			resolveBothReady = resolve;
		});
		const checkBothReady = () => {
			if (
				createdSockets.length === 2 &&
				createdSockets.every((s) => s.sent.length === 1 && s.hasListener("message"))
			) {
				resolveBothReady();
			}
		};

		class MockSocket {
			readyState = 1;
			closed = false;
			sent: string[] = [];
			private listeners = new Map<string, Set<(event: unknown) => void>>();

			constructor() {
				createdSockets.push(this);
				queueMicrotask(() => this.emit("open", {}));
			}

			hasListener(type: string): boolean {
				return (this.listeners.get(type)?.size ?? 0) > 0;
			}

			addEventListener(type: string, fn: (event: unknown) => void) {
				if (!this.listeners.has(type)) this.listeners.set(type, new Set());
				this.listeners.get(type)!.add(fn);
				checkBothReady();
			}

			removeEventListener(type: string, fn: (event: unknown) => void) {
				this.listeners.get(type)?.delete(fn);
			}

			emit(type: string, event: unknown) {
				for (const fn of [...(this.listeners.get(type) ?? [])]) {
					fn(event);
				}
			}

			send(data: string) {
				this.sent.push(data);
				checkBothReady();
			}

			close() {
				this.closed = true;
				this.readyState = 3;
			}
		}

		globalThis.WebSocket = MockSocket as unknown as typeof WebSocket;

		// Helper to create a Blob-like binary frame with controlled resolution order.
		const encoder = new TextEncoder();
		const makeControlledBlob = (payload: Record<string, unknown>) => {
			let resolveBuf!: (buf: ArrayBuffer) => void;
			const promise = new Promise<ArrayBuffer>((resolve) => {
				resolveBuf = resolve;
			});
			const bytes = encoder.encode(JSON.stringify(payload));
			return {
				blob: { arrayBuffer: () => promise },
				resolve: () => resolveBuf(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength)),
			};
		};

		// Start TWO concurrent requests sharing the same sessionId to verify cache isolation.
		const req1Promise = streamOpenAICodexResponses(codexModel, baseContext, {
			apiKey: token,
			transport: "websocket-cached",
			sessionId: "shared-ws-session",
		}).result();
		const req2Promise = streamOpenAICodexResponses(codexModel, baseContext, {
			apiKey: token,
			transport: "websocket-cached",
			sessionId: "shared-ws-session",
		}).result();

		// Wait deterministically for both sockets to connect, send response.create, and register message listeners.
		await bothReadyPromise;
		expect(createdSockets).toHaveLength(2);
		expect(createdSockets[0]!.sent).toHaveLength(1);
		expect(createdSockets[1]!.sent).toHaveLength(1);

		const [ws1, ws2] = createdSockets;
		const f1 = makeControlledBlob({
			type: "response.output_item.added",
			item: { type: "message", id: "m1", role: "assistant", status: "in_progress", content: [] },
		});
		const f2 = makeControlledBlob({ type: "response.content_part.added", part: { type: "output_text", text: "" } });
		const f3 = makeControlledBlob({ type: "response.output_text.delta", delta: "FIRST-" });
		const f4 = makeControlledBlob({ type: "response.output_text.delta", delta: "SECOND" });
		const f5 = makeControlledBlob({
			type: "response.output_item.done",
			item: {
				type: "message",
				id: "m1",
				role: "assistant",
				status: "completed",
				content: [{ type: "output_text", text: "FIRST-SECOND" }],
			},
		});
		const f6 = makeControlledBlob({
			type: "response.completed",
			response: {
				id: "resp_1",
				status: "completed",
				usage: { input_tokens: 1, output_tokens: 2, total_tokens: 3, input_tokens_details: { cached_tokens: 0 } },
			},
		});

		// Emit frames on ws1, then IMMEDIATELY emit close before async arrayBuffer() resolves!
		for (const f of [f1, f2, f3, f4, f5, f6]) {
			ws1.emit("message", { data: f.blob });
		}
		ws1.emit("close", { code: 1000, reason: "normal" });

		// Resolve frames OUT OF ORDER (f4 before f3, f6 before f1) to prove serialization preserves arrival order!
		f6.resolve();
		f4.resolve();
		f5.resolve();
		f2.resolve();
		f3.resolve();
		f1.resolve();

		// Complete ws2 (the concurrent one-off socket) cleanly.
		ws2.emit("message", {
			data: JSON.stringify({
				type: "response.output_item.added",
				item: { type: "message", id: "m2", role: "assistant", status: "in_progress", content: [] },
			}),
		});
		ws2.emit("message", {
			data: JSON.stringify({
				type: "response.output_item.done",
				item: {
					type: "message",
					id: "m2",
					role: "assistant",
					status: "completed",
					content: [{ type: "output_text", text: "REQ2" }],
				},
			}),
		});
		ws2.emit("message", {
			data: JSON.stringify({
				type: "response.completed",
				response: {
					id: "resp_2",
					status: "completed",
					usage: {
						input_tokens: 1,
						output_tokens: 1,
						total_tokens: 2,
						input_tokens_details: { cached_tokens: 0 },
					},
				},
			}),
		});

		const [res1, res2] = await Promise.all([req1Promise, req2Promise]);
		expect(res1.stopReason).toBe("stop");
		expect(res1.content).toMatchObject([{ type: "text", text: "FIRST-SECOND" }]);
		expect(res2.stopReason).toBe("stop");
		expect(res2.content).toMatchObject([{ type: "text", text: "REQ2" }]);
		// ws2 was a one-off socket while ws1 owned the session cache, so ws2 closed without evicting ws1.
		expect(ws2.closed).toBe(true);
		expect(ws1.closed).toBe(false);
	});
});

describe("Mid-stream inactivity timeout across Anthropic, OpenAI Completions, and OpenAI Responses (#6)", () => {
	function makeStalledSseResponse(initialChunk: string): Response {
		const encoder = new TextEncoder();
		let sentInitial = false;
		const body = new ReadableStream<Uint8Array>({
			pull(controller) {
				if (!sentInitial) {
					sentInitial = true;
					controller.enqueue(encoder.encode(initialChunk));
					return;
				}
				// Stall indefinitely after the first chunk.
				return new Promise(() => {});
			},
		});
		return new Response(body, {
			status: 200,
			headers: { "content-type": "text/event-stream" },
		});
	}

	it("aborts a stalled Anthropic SSE stream when timeoutMs expires", async () => {
		vi.useFakeTimers();
		const anthropicModel: Model<"anthropic-messages"> = {
			...getFixtureModel<"anthropic-messages">("anthropic", "claude-sonnet-4-5"),
			baseUrl: "http://anthropic-stall.test",
		};
		const firstEvent =
			'event: message_start\ndata: {"type":"message_start","message":{"id":"msg_stall","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-5","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":0}}}\n\n';
		global.fetch = vi.fn(async () => makeStalledSseResponse(firstEvent)) as typeof fetch;

		const resultPromise = streamAnthropic(anthropicModel, baseContext, {
			apiKey: "sk-ant-test",
			timeoutMs: 50,
		}).result();

		await vi.advanceTimersByTimeAsync(60);
		const result = await resultPromise;
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("Request timed out after 50ms");
	});

	it("aborts a stalled OpenAI Completions SSE stream when timeoutMs expires", async () => {
		vi.useFakeTimers();
		const completionsModel: Model<"openai-completions"> = {
			...getFixtureModel<"openai-completions">("openai", "gpt-4o-mini"),
			api: "openai-completions",
			baseUrl: "http://completions-stall.test/v1",
		};
		const firstChunk =
			'data: {"id":"chatcmpl-stall","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}\n\n';
		global.fetch = vi.fn(async () => makeStalledSseResponse(firstChunk)) as typeof fetch;

		const resultPromise = streamOpenAICompletions(completionsModel, baseContext, {
			apiKey: "sk-test",
			timeoutMs: 50,
		}).result();

		await vi.advanceTimersByTimeAsync(60);
		const result = await resultPromise;
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("Request timed out after 50ms");
	});

	it("aborts a stalled OpenAI Responses SSE stream when timeoutMs expires", async () => {
		vi.useFakeTimers();
		const responsesModel: Model<"openai-responses"> = {
			...getFixtureModel<"openai-responses">("openai", "gpt-5-mini"),
			baseUrl: "http://responses-stall.test/v1",
		};
		const firstEvent =
			'event: response.output_item.added\ndata: {"type":"response.output_item.added","item":{"type":"message","id":"msg_1","role":"assistant","status":"in_progress","content":[]}}\n\n';
		global.fetch = vi.fn(async () => makeStalledSseResponse(firstEvent)) as typeof fetch;

		const resultPromise = streamOpenAIResponses(responsesModel, baseContext, {
			apiKey: "sk-test",
			timeoutMs: 50,
		}).result();

		await vi.advanceTimersByTimeAsync(60);
		const result = await resultPromise;
		expect(result.stopReason).toBe("error");
		expect(result.errorMessage).toContain("Request timed out after 50ms");
	});
});
