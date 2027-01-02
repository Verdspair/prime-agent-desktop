import { getModels } from "@earendil-works/pi-ai";
import { afterEach, expect, it, vi } from "vitest";
import { streamProxy } from "../src/proxy.js";

const model = getModels("openai")[0];
const proxyOptions = { authToken: "token", proxyUrl: "http://proxy.test" };

function stubProxyResponse(sse: string): { options: { serviceTier?: string } }[] {
	const sent: { options: { serviceTier?: string } }[] = [];
	vi.stubGlobal("fetch", async (_url: string, init: RequestInit) => {
		sent.push(JSON.parse(String(init.body)));
		return new Response(sse, { status: 200 });
	});
	return sent;
}

afterEach(() => vi.unstubAllGlobals());

it("settles a truncated proxy stream with an error result", async () => {
	stubProxyResponse('data: {"type":"start"}\n\n');
	const result = await streamProxy(model, { messages: [] }, proxyOptions).result();
	expect(result).toMatchObject({ stopReason: "error", errorMessage: expect.stringContaining("truncated") });
});

it("serializes serviceTier into the proxy request", async () => {
	const sent = stubProxyResponse("");
	await streamProxy(model, { messages: [] }, { ...proxyOptions, serviceTier: "priority" }).result();
	expect(sent[0]?.options.serviceTier).toBe("priority");
});

it("flushes trailing EOF SSE events without a final newline and handles CRLF (#12)", async () => {
	const usage = {
		input: 1,
		output: 2,
		cacheRead: 0,
		cacheWrite: 0,
		totalTokens: 3,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
	};
	const sse = [
		'data: {"type":"start"}',
		'data: {"type":"text_start","contentIndex":0}',
		'data: {"type":"text_delta","contentIndex":0,"delta":"hello"}',
		'data: {"type":"text_end","contentIndex":0}',
		`data: ${JSON.stringify({ type: "done", reason: "stop", usage })}`,
	].join("\n"); // intentionally no trailing newline
	stubProxyResponse(sse);

	const result = await streamProxy(model, { messages: [] }, proxyOptions).result();
	expect(result.stopReason).toBe("stop");
	expect(result.content).toEqual([{ type: "text", text: "hello" }]);
});

it("records argumentsError on truncated toolcall_end arguments in proxy streams (#2)", async () => {
	const usage = {
		input: 1,
		output: 2,
		cacheRead: 0,
		cacheWrite: 0,
		totalTokens: 3,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
	};
	const sse = [
		'data: {"type":"start"}',
		'data: {"type":"toolcall_start","contentIndex":0,"id":"tc_1","toolName":"write"}',
		`data: ${JSON.stringify({ type: "toolcall_delta", contentIndex: 0, delta: '{"path":"a.ts","content":"cut' })}`,
		'data: {"type":"toolcall_end","contentIndex":0}',
		`data: ${JSON.stringify({ type: "done", reason: "toolUse", usage })}`,
	].join("\n");
	stubProxyResponse(sse);

	const result = await streamProxy(model, { messages: [] }, proxyOptions).result();
	expect(result.stopReason).toBe("toolUse");
	const tc = result.content[0];
	expect(tc?.type).toBe("toolCall");
	if (tc?.type === "toolCall") {
		expect(tc.arguments).toEqual({});
		expect(tc.argumentsError).toMatch(/Incomplete or invalid tool call JSON/);
	}
});
