import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { EventEmitter } from "node:events";
import { mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { DaemonBridge } from "../src/daemon-bridge.ts";
import {
	buildInspectDetailCode,
	buildInspectListCode,
	buildInspectPagedListCode,
	buildInspectVarDetailCode,
} from "../src/kernel-runner.ts";
import { ClientWriteQueue, classifyOutboundEvent } from "../src/main.ts";
import { BridgeError } from "../src/protocol.ts";

class MockBackpressureSocket extends EventEmitter {
	destroyed = false;
	backpressure = false;
	written: string[] = [];

	write(chunk: string, _encoding: BufferEncoding, cb?: (err?: Error | null) => void): boolean {
		this.written.push(chunk);
		cb?.(null);
		return !this.backpressure;
	}

	releaseDrain(): void {
		this.backpressure = false;
		this.emit("drain");
	}
}

function makeFakeConn(
	activeSessionId: string,
	opts?: { sessionId?: string; cwd?: string; sessionFile?: string; isStreaming?: boolean },
) {
	const listeners = new Set<(ev: any) => void>();
	const abortCalls: number[] = [];
	let disposed = false;
	const conn = {
		get disposed() {
			return disposed;
		},
		abortCalls,
		emit(ev: any) {
			for (const fn of [...listeners]) fn(ev);
		},
		subscribe(fn: (ev: any) => void) {
			listeners.add(fn);
			return () => listeners.delete(fn);
		},
		async getState() {
			return {
				activeSessionId,
				sessionId: opts?.sessionId ?? `sess-${activeSessionId}`,
				cwd: opts?.cwd ?? process.cwd(),
				sessionFile: opts?.sessionFile,
				isStreaming: opts?.isStreaming ?? false,
			};
		},
		async getInitialSnapshot() {
			return {
				state: await conn.getState(),
				messages: [],
			};
		},
		async flushBufferedSessionEvents() {},
		async abort() {
			abortCalls.push(Date.now());
		},
		async watchSession(_targetId: string) {
			const wListeners = new Set<(ev: any) => void>();
			return {
				emit(ev: any) {
					for (const fn of [...wListeners]) fn(ev);
				},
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

// ---------------------------------------------------------------------------
// 1. main.ts bounded ClientWriteQueue & event priority classification
// ---------------------------------------------------------------------------

test("ClientWriteQueue drains priority RPC responses ahead of streaming tool_execution_update flood", () => {
	const sock = new MockBackpressureSocket();
	const q = new ClientWriteQueue(sock, { maxStreamFrames: 16, maxStreamBytes: 64 * 1024, streamBatchLimit: 100 });

	// First write saturates the pipe buffer (returns false -> waitingForDrain = true).
	sock.backpressure = true;
	q.enqueueStream('{"event":"session.event","idx":0}\n', {
		streamKind: "tool_execution_update",
		coalesceKey: "s1:tc1",
	});
	assert.equal(sock.written.length, 1);
	assert.equal(q.getStats().waitingForDrain, true);

	// Flood 100 streaming frames while backed up.
	for (let i = 1; i <= 100; i++) {
		q.enqueueStream(`{"event":"session.event","idx":${i}}\n`, {
			streamKind: "tool_execution_update",
			coalesceKey: "s1:tc1",
		});
	}

	// Enqueue priority RPC response (e.g. agent.abort) and lifecycle event (agent_end).
	q.enqueuePriority('{"id":"abort-1","ok":true,"result":{"aborted":true}}\n');
	q.enqueuePriority('{"event":"session.event","data":{"event":{"type":"agent_end"}}}\n');

	const statsBeforeDrain = q.getStats();
	assert.equal(statsBeforeDrain.priorityFrames, 2);
	assert.ok(
		statsBeforeDrain.streamFrames <= 16,
		`expected <= 16 queued stream frames, got ${statsBeforeDrain.streamFrames}`,
	);
	assert.equal(statsBeforeDrain.droppedStreamFrames, 100 - 16);

	// Release backpressure -> priority frames MUST jump strictly ahead of queued streaming frames!
	sock.releaseDrain();

	assert.equal(sock.written[1], '{"id":"abort-1","ok":true,"result":{"aborted":true}}\n');
	assert.equal(sock.written[2], '{"event":"session.event","data":{"event":{"type":"agent_end"}}}\n');
	// Remaining queued streaming frames are the NEWEST ones (85..100), older ones were dropped.
	assert.equal(sock.written[3], '{"event":"session.event","idx":85}\n');
	assert.equal(sock.written[sock.written.length - 1], '{"event":"session.event","idx":100}\n');
	assert.equal(q.getStats().streamFrames, 0);
	assert.equal(q.getStats().streamBytes, 0);
	q.close();
});

test("ClientWriteQueue enforces maxStreamBytes cap and drops tool_execution_update before user_python_output", () => {
	const sock = new MockBackpressureSocket();
	const q = new ClientWriteQueue(sock, { maxStreamFrames: 128, maxStreamBytes: 1024, streamBatchLimit: 100 });

	sock.backpressure = true;
	q.enqueueStream("seed\n", { streamKind: "tool_execution_update" });

	const pyFrame = `{"k":"py","d":"${"p".repeat(200)}"}\n`;
	const toolFrameA = `{"k":"toolA","d":"${"a".repeat(350)}"}\n`;
	const toolFrameB = `{"k":"toolB","d":"${"b".repeat(350)}"}\n`;
	const toolFrameC = `{"k":"toolC","d":"${"c".repeat(350)}"}\n`;

	q.enqueueStream(pyFrame, { streamKind: "user_python_output" });
	q.enqueueStream(toolFrameA, { streamKind: "tool_execution_update", coalesceKey: "s1:tc1" });
	q.enqueueStream(toolFrameB, { streamKind: "tool_execution_update", coalesceKey: "s1:tc1" });
	// Adding toolFrameC exceeds 1024 bytes -> must evict toolFrameA first, NOT pyFrame!
	q.enqueueStream(toolFrameC, { streamKind: "tool_execution_update", coalesceKey: "s1:tc1" });

	const stats = q.getStats();
	assert.ok(stats.streamBytes <= 1024, `streamBytes ${stats.streamBytes} exceeded 1024`);
	assert.ok(stats.droppedStreamFrames >= 1);

	sock.releaseDrain();
	assert.ok(sock.written.includes(pyFrame), "user_python_output should be preserved over older tool_execution_update");
	assert.ok(!sock.written.includes(toolFrameA), "oldest tool_execution_update should have been evicted");
	assert.ok(sock.written.includes(toolFrameC), "newest tool_execution_update should be delivered");
	q.close();
});

test("classifyOutboundEvent separates critical lifecycle events from droppable streaming frames", () => {
	assert.equal(
		classifyOutboundEvent({
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "tool_execution_update", toolCallId: "tc-1" } },
		}).priority,
		"stream",
	);
	assert.equal(
		classifyOutboundEvent({
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "user_python_output", chunk: "hi", name: "stdout" } },
		}).priority,
		"stream",
	);
	for (const ev of [
		{
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "message_start" } },
		},
		{
			event: "session.event",
			sessionId: "act-1",
			data: {
				type: "session_event",
				event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "a" } },
			},
		},
		{
			event: "session.event",
			sessionId: "act-1",
			data: {
				type: "session_event",
				event: { type: "message_update", assistantMessageEvent: { type: "thinking_delta", delta: "t" } },
			},
		},
		{
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "message_update", delta: "legacy" } },
		},
		{
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "message_end" } },
		},
		{ event: "session.event", sessionId: "act-1", data: { type: "session_event", event: { type: "agent_end" } } },
		{
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "tool_execution_start" } },
		},
		{
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "tool_execution_end" } },
		},
		{ event: "daemon.disconnected", data: {} },
		{ event: "sessions.updated", data: {} },
		{ event: "roster.update", data: {} },
		{ event: "python.kernel_status", sessionId: "act-1", data: { state: "executing", busy: true } },
	]) {
		assert.equal(classifyOutboundEvent(ev).priority, "priority", `expected priority for ${JSON.stringify(ev)}`);
	}
});

test("ClientWriteQueue preserves strict message_start -> delta -> message_end order and never evicts deltas under tool floods", () => {
	const sock = new MockBackpressureSocket();
	const q = new ClientWriteQueue(sock, { maxStreamFrames: 4, maxStreamBytes: 4096, streamBatchLimit: 2 });

	sock.backpressure = true;
	const enqueueEvent = (ev: { event: string; sessionId?: string; data: unknown }) => {
		const text = `${JSON.stringify(ev)}\n`;
		const cls = classifyOutboundEvent(ev);
		if (cls.priority === "stream") {
			q.enqueueStream(text, { streamKind: cls.streamKind, coalesceKey: cls.coalesceKey });
		} else {
			q.enqueuePriority(text);
		}
	};

	// Seed socket backpressure with an initial tool update frame.
	enqueueEvent({
		event: "session.event",
		sessionId: "act-1",
		data: { type: "session_event", event: { type: "tool_execution_update", toolCallId: "tc-1", chunk: "seed" } },
	});
	assert.equal(q.getStats().waitingForDrain, true);

	// Interleave message_start, deltas, message_end with a heavy flood of tool_execution_update frames.
	enqueueEvent({
		event: "session.event",
		sessionId: "act-1",
		data: { type: "session_event", event: { type: "message_start", id: "m1" } },
	});
	for (let i = 0; i < 20; i++) {
		enqueueEvent({
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "tool_execution_update", toolCallId: "tc-1", idx: i } },
		});
	}
	enqueueEvent({
		event: "session.event",
		sessionId: "act-1",
		data: {
			type: "session_event",
			event: { type: "message_update", assistantMessageEvent: { type: "thinking_delta", delta: "plan " } },
		},
	});
	enqueueEvent({
		event: "session.event",
		sessionId: "act-1",
		data: {
			type: "session_event",
			event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "hello " } },
		},
	});
	enqueueEvent({
		event: "session.event",
		sessionId: "act-1",
		data: {
			type: "session_event",
			event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "world" } },
		},
	});
	for (let i = 20; i < 40; i++) {
		enqueueEvent({
			event: "session.event",
			sessionId: "act-1",
			data: { type: "session_event", event: { type: "tool_execution_update", toolCallId: "tc-1", idx: i } },
		});
	}
	enqueueEvent({
		event: "session.event",
		sessionId: "act-1",
		data: { type: "session_event", event: { type: "message_end", id: "m1" } },
	});

	assert.ok(q.getStats().droppedStreamFrames > 0, "tool flood should evict only streamQueue frames");
	assert.equal(q.getStats().priorityFrames, 5, "all 5 message frames must remain in priorityQueue");

	sock.releaseDrain();
	const messageFrames = sock.written
		.map((line) => JSON.parse(line))
		.map((frame) => frame.data?.event)
		.filter((ev) => ev && ev.type !== "tool_execution_update");
	assert.deepEqual(
		messageFrames.map((ev) =>
			ev.type === "message_update" ? `${ev.assistantMessageEvent.type}:${ev.assistantMessageEvent.delta}` : ev.type,
		),
		["message_start", "thinking_delta:plan ", "text_delta:hello ", "text_delta:world", "message_end"],
	);
	q.close();
});

// ---------------------------------------------------------------------------
// 2. daemon-bridge.ts tool_execution_update & user_python_output coalescing
// ---------------------------------------------------------------------------

test("DaemonBridge coalesces rapid ipython tool_execution_update deltas and flushes immediately on tool_execution_end / agent_end", async (t) => {
	t.mock.timers.enable({ apis: ["setTimeout"] });
	const primaryConn = makeFakeConn("act-1");
	const bridge = new DaemonBridge({
		toolUpdateCoalesceMs: 60,
		toolUpdateMaxFlushChars: 4096,
		createClient: () => ({
			isConnected: true,
			connect: async () => {},
			close: () => {},
			request: async () => ({ success: true, data: {} }),
			waitForHello: async () => ({}),
			onClose: () => () => {},
		}),
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const pushed: any[] = [];
	bridge.setEventSink((ev) => pushed.push(ev));
	(bridge as any).registerSessionEntry(primaryConn, "act-1");

	// Rapid burst of 20 ipython incremental chunks within 1 ms
	for (let i = 0; i < 20; i++) {
		primaryConn.emit({
			type: "session_event",
			event: {
				type: "tool_execution_update",
				toolCallId: "tc-1",
				toolName: "ipython",
				args: i === 0 ? { code: "print(i)" } : undefined,
				partialResult: { content: [{ type: "text", text: `line-${i}\n` }], details: { status: "ok" } },
			},
		});
	}
	// Not flushed yet (buffered inside 60ms window)
	assert.equal(pushed.length, 0);

	// Advance fake timer past 60ms coalesce window -> exactly ONE combined event with all 20 lines!
	t.mock.timers.tick(100);
	assert.equal(pushed.length, 1);
	const mergedText = pushed[0].data.event.partialResult.content[0].text;
	assert.equal(mergedText, Array.from({ length: 20 }, (_, i) => `line-${i}\n`).join(""));
	assert.deepEqual(pushed[0].data.event.args, { code: "print(i)" });

	// Another burst followed immediately by tool_execution_end -> MUST flush BEFORE tool_execution_end!
	primaryConn.emit({
		type: "session_event",
		event: {
			type: "tool_execution_update",
			toolCallId: "tc-1",
			toolName: "ipython",
			partialResult: { content: [{ type: "text", text: "tail-a\n" }], details: { status: "ok" } },
		},
	});
	primaryConn.emit({
		type: "session_event",
		event: {
			type: "tool_execution_update",
			toolCallId: "tc-1",
			toolName: "ipython",
			partialResult: { content: [{ type: "text", text: "tail-b\n" }], details: { status: "ok" } },
		},
	});
	primaryConn.emit({
		type: "session_event",
		event: {
			type: "tool_execution_end",
			toolCallId: "tc-1",
			toolName: "ipython",
			result: { content: [{ type: "text", text: "done" }] },
			isError: false,
		},
	});

	assert.equal(pushed.length, 3);
	assert.equal(pushed[1].data.event.type, "tool_execution_update");
	assert.equal(pushed[1].data.event.partialResult.content[0].text, "tail-a\ntail-b\n");
	assert.equal(pushed[2].data.event.type, "tool_execution_end");

	// Bash cumulative snapshots replace rather than concatenate, and agent_end flushes immediately.
	primaryConn.emit({
		type: "session_event",
		event: {
			type: "tool_execution_update",
			toolCallId: "tc-bash",
			toolName: "bash",
			partialResult: { content: [{ type: "text", text: "step 1\n" }] },
		},
	});
	primaryConn.emit({
		type: "session_event",
		event: {
			type: "tool_execution_update",
			toolCallId: "tc-bash",
			toolName: "bash",
			partialResult: { content: [{ type: "text", text: "step 1\nstep 2\n" }] },
		},
	});
	primaryConn.emit({
		type: "session_event",
		event: { type: "agent_end", messages: [] },
	});
	assert.equal(pushed.length, 5);
	assert.equal(pushed[3].data.event.partialResult.content[0].text, "step 1\nstep 2\n");
	assert.equal(pushed[4].data.event.type, "agent_end");

	await bridge.dispose();
});

test("DaemonBridge caps per-flush size and cleans up coalescer timers on close/dispose", async (t) => {
	t.mock.timers.enable({ apis: ["setTimeout"] });
	const primaryConn = makeFakeConn("act-cap");
	const bridge = new DaemonBridge({
		toolUpdateCoalesceMs: 50,
		toolUpdateMaxFlushChars: 256,
		createClient: () => ({
			isConnected: true,
			connect: async () => {},
			close: () => {},
			request: async () => ({ success: true, data: {} }),
			waitForHello: async () => ({}),
			onClose: () => () => {},
		}),
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const pushed: any[] = [];
	bridge.setEventSink((ev) => pushed.push(ev));
	(bridge as any).registerSessionEntry(primaryConn, "act-cap");

	for (let i = 0; i < 20; i++) {
		primaryConn.emit({
			type: "session_event",
			event: {
				type: "tool_execution_update",
				toolCallId: "tc-flood",
				toolName: "ipython",
				partialResult: { content: [{ type: "text", text: `chunk-${i}-` + "x".repeat(40) + "\n" }] },
			},
		});
	}
	t.mock.timers.tick(90);
	assert.equal(pushed.length, 1);
	const outText: string = pushed[0].data.event.partialResult.content[0].text;
	assert.ok(outText.length <= 256, `flushed text length ${outText.length} exceeded 256 cap`);
	assert.ok(outText.includes("chars omitted"), "should include omission header when truncated");

	// Enqueue pending delta, then dispose immediately -> no late event should fire!
	primaryConn.emit({
		type: "session_event",
		event: {
			type: "tool_execution_update",
			toolCallId: "tc-leak",
			toolName: "ipython",
			partialResult: { content: [{ type: "text", text: "should-not-emit" }] },
		},
	});
	await bridge.dispose();
	t.mock.timers.tick(90);
	assert.equal(pushed.length, 1);
});

// ---------------------------------------------------------------------------
// 3. daemon-bridge.ts inspect dedup, failIfBusy, busy guard & NO paged fallback on timeout/busy/transport error
// ---------------------------------------------------------------------------

test("inspect.list and inspect.detail deduplicate in-flight requests per session and send failIfBusy: true", async () => {
	let listExecCount = 0;
	let detailExecCount = 0;
	const sentExecCmds: any[] = [];
	let releaseList!: () => void;
	const listGate = new Promise<void>((r) => {
		releaseList = r;
	});
	let markListStarted!: () => void;
	const listStarted = new Promise<void>((r) => {
		markListStarted = r;
	});
	let releaseDetail!: () => void;
	const detailGate = new Promise<void>((r) => {
		releaseDetail = r;
	});
	let markDetailStarted!: () => void;
	const detailStarted = new Promise<void>((r) => {
		markDetailStarted = r;
	});

	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => {
			if (cmd.type === "execute_python") {
				sentExecCmds.push(cmd);
				if (cmd.code.includes("__pa_gui_detail__")) {
					detailExecCount++;
					markDetailStarted();
					await detailGate;
					return {
						success: true,
						data: {
							stdout: `__PA_JSON_BEGIN__${JSON.stringify({ name: "df", type: "int", repr: "42", isImage: false, isDataFrame: false, sizeLabel: "2 chars" })}__PA_JSON_END__`,
							status: "ok",
						},
					};
				}
				listExecCount++;
				markListStarted();
				await listGate;
				return {
					success: true,
					data: {
						stdout: `__PA_JSON_BEGIN__${JSON.stringify([{ name: "x", type: "int", reprPreview: "1" }])}__PA_JSON_END__`,
						status: "ok",
					},
				};
			}
			return { success: true, data: { sessions: [] } };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};

	const primaryConn = makeFakeConn("act-root", { sessionId: "sess-root" });
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-root", fakeClient);
	b.primary.sessionId = "sess-root";
	b.indexSessionEntryAliases(b.primary);

	// 3 concurrent inspect.list calls using different id aliases -> only 1 execute_python!
	const p1 = bridge.handleRequest("inspect.list", { sessionId: "act-root" });
	const p2 = bridge.handleRequest("inspect.list", { activeSessionId: "act-root" });
	const p3 = bridge.handleRequest("inspect.list", { sessionId: "sess-root" });
	await listStarted;
	releaseList();
	const [r1, r2, r3] = (await Promise.all([p1, p2, p3])) as any[];
	assert.equal(listExecCount, 1);
	assert.equal(r1.variables[0].name, "x");
	assert.equal(r2.variables[0].name, "x");
	assert.equal(r3.variables[0].name, "x");
	assert.equal(sentExecCmds[0].failIfBusy, true);

	// 2 concurrent inspect.detail calls for the same var -> only 1 execute_python!
	const d1 = bridge.handleRequest("inspect.detail", { sessionId: "act-root", name: "df" });
	const d2 = bridge.handleRequest("inspect.detail", { activeSessionId: "act-root", name: "df" });
	await detailStarted;
	releaseDetail();
	const [dr1, dr2] = (await Promise.all([d1, d2])) as any[];
	assert.equal(detailExecCount, 1);
	assert.equal(dr1.name, "df");
	assert.equal(dr2.name, "df");
	assert.equal(sentExecCmds[1].failIfBusy, true);

	await bridge.dispose();
});

test("inspect.list NEVER falls back to inspectListPagedViaStdout on timeout, kernel_busy, transport error, or local busy guard", async () => {
	for (const scenario of [
		"timeout_transport",
		"timeout_supervisor_reply",
		"timeout_daemon_reply",
		"timeout_legacy_daemon",
		"kernel_busy",
		"transport",
	] as const) {
		let execCalls = 0;
		let lastExecCmd: any;
		let lastRpcTimeout: number | undefined;
		const abortCmds: any[] = [];
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			supportsServerCapability: (cap: string) =>
				scenario === "timeout_legacy_daemon" ? cap !== "scoped_python_abort" : true,
			request: async (cmd: any, rpcTimeoutMs?: number) => {
				if (cmd.type === "execute_python") {
					execCalls++;
					lastExecCmd = cmd;
					lastRpcTimeout = rpcTimeoutMs;
					if (scenario === "timeout_transport" || scenario === "timeout_legacy_daemon") {
						throw new Error("Timed out after 30000ms waiting for daemon command execute_python");
					}
					if (scenario === "timeout_supervisor_reply") {
						return {
							success: false,
							error: "Timed out after 35000ms waiting for worker response to execute_python",
						};
					}
					if (scenario === "timeout_daemon_reply") {
						return {
							success: true,
							data: {
								stdout: "",
								stderr: "",
								status: "aborted",
								error: {
									ename: "TimeoutError",
									evalue: "Python execution timed out after 30000ms",
									traceback: [],
								},
							},
						};
					}
					if (scenario === "kernel_busy") {
						return { success: false, error: "Kernel is busy executing another cell" };
					}
					throw new Error("Socket closed unexpectedly");
				}
				if (cmd.type === "abort_python") {
					abortCmds.push(cmd);
				}
				return { success: true, data: {} };
			},
			waitForHello: async () => ({}),
			onClose: () => () => {},
		};
		const primaryConn = makeFakeConn("act-root");
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => {},
			attach: async () => primaryConn as any,
		});
		const b = bridge as any;
		b.client = fakeClient;
		b.clientSocketPath = b.socketPath;
		b.daemonReady = true;
		b.primary = b.registerSessionEntry(primaryConn, "act-root", fakeClient);

		await assert.rejects(
			() => bridge.handleRequest("inspect.list", { sessionId: "act-root" }),
			(err: any) => {
				if (scenario === "kernel_busy") {
					assert.equal(err.code, "kernel_busy");
					assert.match(err.message, /Kernel is busy/i);
				} else if (scenario.startsWith("timeout")) {
					assert.equal(err.code, "timeout");
				}
				return true;
			},
		);
		assert.equal(execCalls, 1, `scenario=${scenario} must NOT invoke inspectListPagedViaStdout fallback`);
		assert.equal(typeof lastExecCmd?.runId, "string");
		assert.equal(lastExecCmd?.timeoutMs, 30_000);
		assert.equal(lastRpcTimeout, scenario === "timeout_legacy_daemon" ? 30_000 : 35_000);
		if (scenario === "timeout_transport" || scenario === "timeout_supervisor_reply") {
			assert.equal(abortCmds.length, 1);
			assert.equal(abortCmds[0].activeSessionId, "act-root");
			assert.equal(abortCmds[0].runId, lastExecCmd.runId);
		} else {
			assert.equal(abortCmds.length, 0);
		}
		await bridge.dispose();
	}

	// User Python code raising its own TimeoutError (status: "error", not daemon-aborted) must preserve stdout/traceback.
	{
		const abortCmds: any[] = [];
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			supportsServerCapability: () => true,
			request: async (cmd: any) => {
				if (cmd.type === "execute_python") {
					return {
						success: true,
						data: {
							stdout: "before timeout\n",
							stderr: "",
							status: "error",
							error: {
								ename: "TimeoutError",
								evalue: "connect timed out",
								traceback: ["Traceback...", "TimeoutError: connect timed out"],
							},
						},
					};
				}
				if (cmd.type === "abort_python") abortCmds.push(cmd);
				return { success: true, data: {} };
			},
			waitForHello: async () => ({}),
			onClose: () => () => {},
		};
		const primaryConn = makeFakeConn("act-user-timeout");
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => {},
			attach: async () => primaryConn as any,
		});
		const b = bridge as any;
		b.client = fakeClient;
		b.clientSocketPath = b.socketPath;
		b.daemonReady = true;
		b.primary = b.registerSessionEntry(primaryConn, "act-user-timeout", fakeClient);

		const execRes = (await bridge.handleRequest("python.exec", {
			sessionId: "act-user-timeout",
			code: "raise TimeoutError('connect timed out')",
			timeoutMs: 30_000,
		})) as any;
		assert.equal(execRes.stdout, "before timeout\n");
		assert.match(execRes.error, /TimeoutError: connect timed out/);
		assert.equal(abortCmds.length, 0);
		await bridge.dispose();
	}

	// Local busy-cell guard: LLM thinking (agent_start) and non-Python tools must NOT block inspect,
	// while Python tool calls (ipython) and user_python_start MUST fail fast locally and emit python.kernel_status!
	{
		let execCalls = 0;
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			request: async (cmd: any) => {
				if (cmd.type === "execute_python") {
					execCalls++;
					const code = String(cmd.code ?? "");
					if (code.includes("def _pa_var_detail") || code.includes('"x"')) {
						return {
							success: true,
							data: {
								stdout:
									'__PA_JSON_BEGIN__{"name":"x","type":"int","reprPreview":"42","value":42}__PA_JSON_END__',
								status: "ok",
							},
						};
					}
					return { success: true, data: { stdout: "__PA_JSON_BEGIN__[]__PA_JSON_END__", status: "ok" } };
				}
				return { success: true, data: {} };
			},
			waitForHello: async () => ({}),
			onClose: () => () => {},
		};
		const primaryConn = makeFakeConn("act-busy");
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async () => {},
			attach: async () => primaryConn as any,
		});
		const statusEvents: any[] = [];
		bridge.setEventSink((ev) => {
			if (ev.event === "python.kernel_status") statusEvents.push(ev);
		});
		const b = bridge as any;
		b.client = fakeClient;
		b.clientSocketPath = b.socketPath;
		b.daemonReady = true;
		b.primary = b.registerSessionEntry(primaryConn, "act-busy", fakeClient);

		// 1) LLM thinking/streaming (agent_start) MUST NOT block inspect.list or inspect.detail
		primaryConn.emit({ type: "session_event", event: { type: "agent_start" } });
		const duringThinkingList = (await bridge.handleRequest("inspect.list", { sessionId: "act-busy" })) as any;
		assert.deepEqual(duringThinkingList.variables, []);
		const duringThinkingDetail = (await bridge.handleRequest("inspect.detail", {
			sessionId: "act-busy",
			name: "x",
		})) as any;
		assert.equal(duringThinkingDetail.name, "x");
		assert.equal(execCalls, 2);

		// 2) Non-Python tool (websearch) MUST NOT block inspect.list or inspect.detail or emit python.kernel_status
		primaryConn.emit({
			type: "session_event",
			event: { type: "tool_execution_start", toolCallId: "tc-web", toolName: "websearch", args: { query: "test" } },
		});
		const duringWebList = (await bridge.handleRequest("inspect.list", { sessionId: "act-busy" })) as any;
		assert.deepEqual(duringWebList.variables, []);
		const duringWebDetail = (await bridge.handleRequest("inspect.detail", {
			sessionId: "act-busy",
			name: "x",
		})) as any;
		assert.equal(duringWebDetail.name, "x");
		assert.equal(execCalls, 4);
		assert.equal(statusEvents.length, 0);
		primaryConn.emit({
			type: "session_event",
			event: { type: "tool_execution_end", toolCallId: "tc-web", toolName: "websearch" },
		});
		assert.equal(statusEvents.length, 0);

		// 3) Python tool (ipython) MUST fail fast locally with 0 daemon calls and push executing -> idle status
		const callsBeforeIpython = execCalls;
		primaryConn.emit({
			type: "session_event",
			event: {
				type: "tool_execution_start",
				toolCallId: "tc-py",
				toolName: "ipython",
				args: { code: "x = 1\nprint(x)" },
			},
		});
		assert.equal(statusEvents.length, 1);
		assert.equal(statusEvents[0].data.state, "executing");
		assert.equal(statusEvents[0].data.busy, true);
		assert.equal(statusEvents[0].data.source, "tool");
		assert.equal(statusEvents[0].data.toolName, "ipython");
		assert.equal(statusEvents[0].data.codePreview, "x = 1 print(x)");
		assert.equal(statusEvents[0].data.agentBusy, true);
		await assert.rejects(
			() => bridge.handleRequest("inspect.list", { sessionId: "act-busy" }),
			(err: any) =>
				err instanceof BridgeError &&
				err.code === "kernel_busy" &&
				err.message === "Kernel is busy executing another Python cell",
		);
		assert.equal(execCalls, callsBeforeIpython, "ipython busy guard must fail fast before hitting daemon");

		primaryConn.emit({
			type: "session_event",
			event: { type: "tool_execution_end", toolCallId: "tc-py", toolName: "ipython" },
		});
		assert.equal(statusEvents.length, 2);
		assert.equal(statusEvents[1].data.state, "idle");
		assert.equal(statusEvents[1].data.busy, false);

		const afterIpython = (await bridge.handleRequest("inspect.list", { sessionId: "act-busy" })) as any;
		assert.deepEqual(afterIpython.variables, []);
		assert.equal(execCalls, callsBeforeIpython + 1);

		// 4) user_python_start MUST fail fast locally with 0 daemon calls and push executing -> idle status
		const callsBeforeUserPy = execCalls;
		primaryConn.emit({
			type: "session_event",
			event: { type: "user_python_start", code: "sum(range(100))", runId: "r-py-1" },
		});
		assert.equal(statusEvents.length, 3);
		assert.equal(statusEvents[2].data.state, "executing");
		assert.equal(statusEvents[2].data.busy, true);
		assert.equal(statusEvents[2].data.source, "user_python");
		assert.equal(statusEvents[2].data.codePreview, "sum(range(100))");
		await assert.rejects(
			() => bridge.handleRequest("inspect.detail", { sessionId: "act-busy", name: "x" }),
			(err: any) => err instanceof BridgeError && err.code === "kernel_busy",
		);
		assert.equal(execCalls, callsBeforeUserPy, "user_python busy guard must fail fast before hitting daemon");

		primaryConn.emit({ type: "session_event", event: { type: "user_python_end", runId: "r-py-1", result: {} } });
		assert.equal(statusEvents.length, 4);
		assert.equal(statusEvents[3].data.state, "idle");
		assert.equal(statusEvents[3].data.busy, false);

		const afterUserPy = (await bridge.handleRequest("inspect.list", { sessionId: "act-busy" })) as any;
		assert.deepEqual(afterUserPy.variables, []);
		assert.equal(execCalls, callsBeforeUserPy + 1);

		primaryConn.emit({ type: "session_event", event: { type: "agent_end", messages: [] } });
		await bridge.dispose();
	}
});

// ---------------------------------------------------------------------------
// 4. daemon-bridge.ts agent.abort fallback for watched-only / closed / unattached sessions
// ---------------------------------------------------------------------------

test("agent.abort falls back to direct daemon abort for watched-only, closed, and unattached sessions", async () => {
	const abortCommands: any[] = [];
	const summaries = [
		{ id: "act-root", activeSessionId: "act-root", sessionId: "sess-root", cwd: process.cwd() },
		{ id: "act-watched", activeSessionId: "act-watched", sessionId: "sess-watched", cwd: process.cwd() },
		{
			id: "act-unattached",
			activeSessionId: "act-unattached",
			sessionId: "sess-unattached",
			rlmChildId: "child-99",
			cwd: process.cwd(),
		},
	];
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => {
			if (cmd.type === "list") return { success: true, data: { sessions: summaries } };
			if (cmd.type === "abort") {
				abortCommands.push(cmd);
				return { success: true, data: { aborted: true } };
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};
	const primaryConn = makeFakeConn("act-root", { sessionId: "sess-root" });
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-root", fakeClient);

	// Case A: Watched-only session (using persistent sessionId alias -> watcher maps to act-watched)
	await bridge.handleRequest("session.watch", { sessionId: "sess-watched" });
	const rWatched = (await bridge.handleRequest("agent.abort", { sessionId: "sess-watched" })) as any;
	assert.equal(rWatched.aborted, true);
	assert.equal(abortCommands[0].activeSessionId, "act-watched");

	// Case B: Closed/inactive entry still in sessions map
	const closedConn = makeFakeConn("act-closed", { sessionId: "sess-closed" });
	const closedEntry = b.registerSessionEntry(closedConn, "act-closed", fakeClient);
	closedEntry.active = false;
	const rClosed = (await bridge.handleRequest("agent.abort", { sessionId: "act-closed" })) as any;
	assert.equal(rClosed.aborted, true);
	assert.equal(abortCommands[1].activeSessionId, "act-closed");
	assert.equal(closedConn.abortCalls.length, 0);

	// Case C: Unattached session resolved via daemon list (by rlmChildId)
	const rUnattached = (await bridge.handleRequest("agent.abort", { sessionId: "child-99" })) as any;
	assert.equal(rUnattached.aborted, true);
	assert.equal(abortCommands[2].activeSessionId, "act-unattached");

	// Case D: Unknown raw id -> sends direct abort with raw id instead of throwing session_not_found
	const rRaw = (await bridge.handleRequest("agent.abort", { sessionId: "act-ephemeral" })) as any;
	assert.equal(rRaw.aborted, true);
	assert.equal(abortCommands[3].activeSessionId, "act-ephemeral");

	await bridge.dispose();
});

// ---------------------------------------------------------------------------
// 5. Reconnect cleanup, daemon.connect sessionPath preservation, and sessions.list recovering
// ---------------------------------------------------------------------------

test("client.onClose and doDaemonConnect retire stale non-primary entries and daemon.connect preserves requested sessionPath", async () => {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "pa-reconnect-test-")));
	const savedPath = join(dir, "focused.jsonl");
	const originalCwd = join(dir, "workspace-orig");
	writeFileSync(
		savedPath,
		`${JSON.stringify({ type: "session", id: "sess-focused", cwd: originalCwd, timestamp: new Date().toISOString() })}\n`,
		"utf8",
	);

	let closeListener: ((err: Error) => void) | undefined;
	const createCalls: any[] = [];
	const attachedIds: string[] = [];
	const conns = new Map<string, ReturnType<typeof makeFakeConn>>();
	let activeList: any[] = [
		{
			id: "act-other",
			activeSessionId: "act-other",
			sessionId: "sess-other",
			cwd: dir,
			sessionFile: join(dir, "other.jsonl"),
		},
		{
			id: "act-focused",
			activeSessionId: "act-focused",
			sessionId: "sess-focused",
			cwd: originalCwd,
			sessionFile: savedPath,
		},
	];

	let clientConnected = true;
	const makeClient = () => ({
		get isConnected() {
			return clientConnected;
		},
		connect: async () => {
			clientConnected = true;
		},
		close: () => {
			clientConnected = false;
		},
		request: async (cmd: any) => {
			if (cmd.type === "list") return { success: true, data: { sessions: activeList } };
			if (cmd.type === "create") {
				createCalls.push(cmd);
				return {
					success: true,
					data: {
						id: "act-reopened",
						activeSessionId: "act-reopened",
						sessionId: "sess-focused",
						cwd: cmd.config?.cwd ?? dir,
						sessionFile: cmd.sessionPath,
					},
				};
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: (fn: (err: Error) => void) => {
			closeListener = fn;
			return () => {
				if (closeListener === fn) closeListener = undefined;
			};
		},
	});

	try {
		const bridge = new DaemonBridge({
			createClient: () => makeClient() as any,
			ensureDaemon: async () => {},
			attach: async (_c, activeId) => {
				attachedIds.push(activeId);
				const c = makeFakeConn(activeId, {
					sessionFile: activeId === "act-focused" || activeId === "act-reopened" ? savedPath : undefined,
					cwd: activeId === "act-focused" || activeId === "act-reopened" ? originalCwd : dir,
				});
				conns.set(activeId, c);
				return c as any;
			},
		});

		// 1. daemon.connect with sessionPath prefers matching active session over act-other.
		const res1 = (await bridge.handleRequest("daemon.connect", { cwd: dir, sessionPath: savedPath })) as any;
		assert.equal(res1.state.activeSessionId, "act-focused");
		assert.equal(createCalls.length, 0);

		// Attach a stale non-primary child entry, then fire client.onClose -> non-primary MUST be disposed & removed!
		const b = bridge as any;
		const orphanConn = makeFakeConn("act-orphan-child");
		b.registerSessionEntry(orphanConn, "act-orphan-child", b.client);
		assert.ok(b.sessions.has("act-orphan-child"));

		clientConnected = false;
		closeListener?.(new Error("daemon crashed"));
		assert.equal(orphanConn.disposed, true, "orphan non-primary connection must be disposed on disconnect");
		assert.equal(b.sessions.has("act-orphan-child"), false, "orphan non-primary entry must be removed from sessions");

		// 2. Daemon restarted: activeList no longer has act-focused (only act-other).
		// Calling daemon.connect with sessionPath MUST reopen savedPath with its original header cwd (NOT attach act-other!).
		activeList = [
			{
				id: "act-other",
				activeSessionId: "act-other",
				sessionId: "sess-other",
				cwd: dir,
				sessionFile: join(dir, "other.jsonl"),
			},
		];
		const res2 = (await bridge.handleRequest("daemon.connect", { cwd: dir, sessionPath: savedPath })) as any;
		assert.equal(res2.state.activeSessionId, "act-reopened");
		assert.equal(createCalls.length, 1);
		assert.equal(createCalls[0].sessionPath, savedPath);
		assert.equal(createCalls[0].config.cwd, originalCwd);

		await bridge.dispose();
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("sessions.list preserves recovering sessions and their status metadata from Supervisor", async () => {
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
							{
								id: "act-ready",
								activeSessionId: "act-ready",
								sessionId: "sess-ready",
								sessionName: "Ready",
								cwd: process.cwd(),
								workerState: "ready",
							},
							{
								id: "act-rec",
								activeSessionId: "act-rec",
								sessionId: "sess-rec",
								sessionName: "Recovering Worker",
								cwd: process.cwd(),
								workerState: "recovering",
								statusLabel: "recovering",
								workerPid: 4242,
							},
						],
					},
				};
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};
	const primaryConn = makeFakeConn("act-ready");
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-ready", fakeClient);

	const res = (await bridge.handleRequest("sessions.list", { sessionFilterScope: "active_daemon" })) as any;
	assert.equal(res.sessions.length, 2);
	const rec = res.sessions.find((s: any) => s.activeSessionId === "act-rec");
	assert.ok(rec, "recovering session must not be dropped");
	assert.equal(rec.workerState, "recovering");
	assert.equal(rec.statusLabel, "recovering");
	assert.equal(rec.status, "recovering");
	assert.equal(rec.recovering, true);
	assert.equal(rec.workerPid, 4242);

	await bridge.dispose();
});

// ---------------------------------------------------------------------------
// 6. kernel-runner.ts bounded preview & detail serialization on huge Python objects
// ---------------------------------------------------------------------------

function findPythonBin(): string | undefined {
	for (const bin of ["python3", "python"]) {
		const res = spawnSync(bin, ["--version"], { encoding: "utf8", timeout: 5000 });
		if (res.status === 0) return bin;
	}
	return undefined;
}

test("kernel-runner inspect builders safely bound repr and JSON payload on huge strings/lists/dicts/sets/bytes/custom objects", (t) => {
	const pyBin = findPythonBin();
	if (!pyBin) {
		t.skip("No python interpreter on PATH");
		return;
	}

	const listCode = buildInspectListCode();
	const detailStrCode = buildInspectVarDetailCode("huge_str");
	const detailDictCode = buildInspectVarDetailCode("huge_dict");
	const detailNestedCode = buildInspectDetailCode("huge_nested");
	const pagedCode = buildInspectPagedListCode(0, 48);

	const driver = `
import base64, contextlib, io, json, sys, time

class ExplosiveBigObj:
    def __len__(self):
        return 500000
    def __repr__(self):
        raise AssertionError("unbounded repr() must NOT be called on huge objects")

class FakeDataFrame:
    def __init__(self):
        self.shape = (100000, 50)
        self.columns = [f"col_{i}" for i in range(50)]
        self.iloc = self
    def __getitem__(self, key):
        return self
    def to_dict(self):
        return {}
    def itertuples(self, index=False, name=None):
        return iter([(1, "a"), (2, "b")])
    def __repr__(self):
        raise AssertionError("unbounded DataFrame repr() must NOT be called")

ns = {
    "huge_str": "A" * 2_000_000,
    "huge_bytes": b"B" * 2_000_000,
    "huge_list": list(range(200_000)),
    "huge_nested": ["X" * 1_000_000, "Y" * 1_000_000],
    "huge_dict": {f"k_{i}": "v" * 300 for i in range(10_000)},
    "huge_set": set(range(100_000)),
    "explosive": ExplosiveBigObj(),
    "fake_df": FakeDataFrame(),
    "small_dict": {"a": 1, "b": [2, 3]},
    "nan_val": float("nan"),
}

snippets = json.loads(sys.stdin.read())
results = {}
for name, code in snippets.items():
    buf = io.StringIO()
    ns_copy = dict(ns)
    t0 = time.perf_counter()
    with contextlib.redirect_stdout(buf):
        exec(code, ns_copy)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    out = buf.getvalue()
    if "__PA_B64_BEGIN__" in out:
        parts = [ln[len("__PA_B64_PART__"):] for ln in out.splitlines() if ln.startswith("__PA_B64_PART__")]
        raw_text = base64.b64decode("".join(parts)).decode("utf-8")
    else:
        s = out.index("__PA_JSON_BEGIN__") + len("__PA_JSON_BEGIN__")
        e = out.index("__PA_JSON_END__")
        raw_text = out[s:e]
    parsed = json.loads(raw_text)
    results[name] = {"elapsed_ms": elapsed_ms, "json_len": len(raw_text), "parsed": parsed}

print(json.dumps(results))
`;

	const proc = spawnSync(pyBin, ["-c", driver], {
		input: JSON.stringify({
			list: listCode,
			detailStr: detailStrCode,
			detailDict: detailDictCode,
			detailNested: detailNestedCode,
			paged: pagedCode,
		}),
		encoding: "utf8",
		timeout: 15_000,
	});
	assert.equal(proc.status, 0, `python driver failed:\nstdout=${proc.stdout}\nstderr=${proc.stderr}`);
	const results = JSON.parse(proc.stdout);

	// Inspect list: fast and tiny payload despite multi-MB variables
	assert.ok(results.list.json_len < 16_000, `list JSON too large: ${results.list.json_len}`);
	assert.ok(results.list.elapsed_ms < 2000, `list took too long: ${results.list.elapsed_ms}ms`);
	const byName = new Map<string, any>(results.list.parsed.map((v: any) => [v.name, v]));
	assert.ok(byName.get("huge_str").reprPreview.includes("2000000 chars"));
	assert.ok(byName.get("huge_list").reprPreview.includes("200000 items"));
	assert.ok(byName.get("huge_dict").reprPreview.includes("10000 keys"));
	assert.ok(byName.get("huge_set").reprPreview.includes("100000 items"));
	assert.ok(byName.get("huge_bytes").reprPreview.includes("2000000 bytes"));
	assert.ok(byName.get("explosive").reprPreview.includes("len=500000"));
	assert.ok(byName.get("fake_df").reprPreview.includes("DataFrame(shape=(100000, 50)"));

	// Inspect var detail on huge string: bounded repr & value, preserves Desktop schema
	assert.ok(results.detailStr.json_len < 64_000, `detailStr JSON too large: ${results.detailStr.json_len}`);
	assert.equal(results.detailStr.parsed.sizeLabel, "2000000 chars");
	assert.equal(results.detailStr.parsed.isImage, false);
	assert.equal(results.detailStr.parsed.isDataFrame, false);
	assert.ok(results.detailStr.parsed.repr.length <= 20_100);
	assert.ok(typeof results.detailStr.parsed.value === "string" && results.detailStr.parsed.value.length <= 5000);

	// Inspect var detail on huge dict: bounded value & repr, keeps dict object for Desktop child tree
	assert.ok(results.detailDict.json_len < 160_000, `detailDict JSON too large: ${results.detailDict.json_len}`);
	assert.equal(results.detailDict.parsed.sizeLabel, "10000 items");
	assert.equal(typeof results.detailDict.parsed.value, "object");
	assert.ok(Object.keys(results.detailDict.parsed.value).length <= 201);

	// Inspect detail (eval) on list containing two 1M-char strings: bounded!
	assert.ok(results.detailNested.json_len < 32_000, `detailNested JSON too large: ${results.detailNested.json_len}`);
	assert.ok(Array.isArray(results.detailNested.parsed.value));
	assert.ok(results.detailNested.parsed.value[0].includes("1000000 chars"));

	// Paged fallback code also uses safe bounded preview (does NOT trigger ExplosiveBigObj.__repr__)
	assert.ok(results.paged.json_len < 16_000);
	assert.ok(
		results.paged.parsed.variables.some((v: any) => v.name === "explosive" && v.reprPreview.includes("len=500000")),
	);
});

test("DaemonBridge coalesces user_python_output chunks, preserves stdout/stderr ordering, and flushes on user_python_end", async () => {
	const primaryConn = makeFakeConn("act-py-coal");
	const bridge = new DaemonBridge({
		toolUpdateCoalesceMs: 60,
		toolUpdateMaxFlushChars: 4096,
		createClient: () => ({
			isConnected: true,
			connect: async () => {},
			close: () => {},
			request: async () => ({ success: true, data: {} }),
			waitForHello: async () => ({}),
			onClose: () => () => {},
		}),
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const pushed: any[] = [];
	bridge.setEventSink((ev) => pushed.push(ev));
	(bridge as any).registerSessionEntry(primaryConn, "act-py-coal");

	primaryConn.emit({ type: "session_event", event: { type: "user_python_start", code: "x", runId: "r1" } });
	primaryConn.emit({
		type: "session_event",
		event: { type: "user_python_output", chunk: "a\n", name: "stdout", runId: "r1" },
	});
	primaryConn.emit({
		type: "session_event",
		event: { type: "user_python_output", chunk: "b\n", name: "stdout", runId: "r1" },
	});
	// Switching to stderr MUST flush buffered stdout first to preserve interleaving order!
	primaryConn.emit({
		type: "session_event",
		event: { type: "user_python_output", chunk: "err1\n", name: "stderr", runId: "r1" },
	});
	primaryConn.emit({
		type: "session_event",
		event: { type: "user_python_output", chunk: "err2\n", name: "stderr", runId: "r1" },
	});
	primaryConn.emit({ type: "session_event", event: { type: "user_python_end", runId: "r1", result: {} } });

	const sessionEvents = pushed.filter((p) => p.event === "session.event");
	const kernelStatuses = pushed.filter((p) => p.event === "python.kernel_status");
	const types = sessionEvents.map((p) => p.data.event.type);
	assert.deepEqual(types, ["user_python_start", "user_python_output", "user_python_output", "user_python_end"]);
	assert.equal(sessionEvents[1].data.event.name, "stdout");
	assert.equal(sessionEvents[1].data.event.chunk, "a\nb\n");
	assert.equal(sessionEvents[2].data.event.name, "stderr");
	assert.equal(sessionEvents[2].data.event.chunk, "err1\nerr2\n");
	assert.deepEqual(
		kernelStatuses.map((p) => ({ state: p.data.state, busy: p.data.busy })),
		[
			{ state: "executing", busy: true },
			{ state: "idle", busy: false },
		],
	);

	await bridge.dispose();
});

test("GuiHostServer end-to-end handles RPC requests promptly under streaming tool_execution_update flood", async () => {
	const { GuiHostServer } = await import("../src/main.ts");
	const { createConnection } = await import("node:net");
	const { randomUUID } = await import("node:crypto");

	const primaryConn = makeFakeConn("act-srv");
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => {
			if (cmd.type === "abort") return { success: true, data: { aborted: true } };
			return { success: true, data: { sessions: [] } };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-srv", fakeClient);

	const pipePath =
		process.platform === "win32"
			? `\\\\.\\pipe\\pa-gui-host-bp-test-${randomUUID().slice(0, 8)}`
			: join(tmpdir(), `pa-gui-host-bp-${randomUUID().slice(0, 8)}.sock`);

	const server = new GuiHostServer({ pipePath, bridge, maxStreamFrames: 16, maxStreamBytes: 64 * 1024 });
	await server.start();
	try {
		const sock = createConnection(pipePath);
		await new Promise<void>((res, rej) => {
			sock.once("connect", () => res());
			sock.once("error", rej);
		});

		const received: any[] = [];
		let resolveAbortResp!: (msg: any) => void;
		const abortRespPromise = new Promise<any>((r) => {
			resolveAbortResp = r;
		});
		let buf = "";
		sock.setEncoding("utf8");
		sock.on("data", (chunk: string) => {
			buf += chunk;
			let idx = buf.indexOf("\n");
			while (idx !== -1) {
				const line = buf.slice(0, idx).trim();
				buf = buf.slice(idx + 1);
				if (line) {
					const parsed = JSON.parse(line);
					received.push(parsed);
					if (parsed.id === "req-abort-1") resolveAbortResp(parsed);
				}
				idx = buf.indexOf("\n");
			}
		});

		// Push a burst of streaming events + send agent.abort RPC concurrently
		for (let i = 0; i < 40; i++) {
			(server as any).broadcastEvent({
				event: "session.event",
				sessionId: "act-srv",
				data: {
					activeSessionId: "act-srv",
					type: "session_event",
					event: {
						type: "tool_execution_update",
						toolCallId: "tc-live",
						toolName: "ipython",
						partialResult: { content: [{ type: "text", text: `line ${i}\n` }] },
					},
				},
			});
		}
		sock.write(`${JSON.stringify({ id: "req-abort-1", method: "agent.abort", params: { sessionId: "act-srv" } })}\n`);

		const abortResp = await abortRespPromise;
		assert.ok(abortResp, "agent.abort response must arrive promptly");
		assert.equal(abortResp.ok, true);
		assert.equal(abortResp.result.aborted, true);
		assert.equal(primaryConn.abortCalls.length, 1);

		sock.destroy();
	} finally {
		await server.stop();
	}
});

test("DaemonBridge.connect and sessionOpen never attach to failed workers, creating or reopening with fresh launchEnv", async () => {
	const sentCommands: any[] = [];
	const attachedIds: string[] = [];
	const currentSessions: any[] = [
		{
			id: "act-failed",
			activeSessionId: "act-failed",
			sessionId: "sess-failed",
			sessionFile: "/tmp/failed-session.jsonl",
			cwd: "/tmp/proj",
			runtimeKind: "top-level",
			workerState: "failed",
			statusLabel: "failed",
		},
	];
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => {
			sentCommands.push(cmd);
			if (cmd.type === "list") {
				return { success: true, data: { sessions: currentSessions } };
			}
			if (cmd.type === "create") {
				const newId = cmd.sessionPath ? "act-reopened" : "act-fresh";
				return {
					success: true,
					data: {
						id: newId,
						activeSessionId: newId,
						sessionId: cmd.sessionPath ? "sess-failed" : "sess-fresh",
						sessionFile: cmd.sessionPath ?? "/tmp/fresh-session.jsonl",
						cwd: cmd.config?.cwd ?? "/tmp/proj",
						runtimeKind: "top-level",
						workerState: "running",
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
		attach: async (_client: any, sid: string) => {
			attachedIds.push(sid);
			return makeFakeConn(sid, { cwd: "/tmp/proj" }) as any;
		},
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;

	// 1) Startup connect() sees only a failed session -> creates a fresh session instead of attaching to act-failed
	await bridge.handleRequest("daemon.connect", { cwd: "/tmp/proj" });
	assert.deepEqual(attachedIds, ["act-fresh"]);
	assert.ok(
		sentCommands.some((c) => c.type === "create" && !c.sessionPath),
		"connect() must create a fresh session when only failed sessions exist",
	);

	// 2) sessions.open on the failed sessionPath -> sends create { sessionPath } instead of attach(act-failed)
	sentCommands.length = 0;
	attachedIds.length = 0;
	await bridge.handleRequest("session.open", { sessionPath: "/tmp/failed-session.jsonl" });
	assert.deepEqual(attachedIds, ["act-reopened"]);
	assert.ok(
		sentCommands.some(
			(c) =>
				c.type === "create" && typeof c.sessionPath === "string" && c.sessionPath.includes("failed-session.jsonl"),
		),
		"sessions.open must revive a failed worker via create { sessionPath }",
	);

	await bridge.dispose();
});

test("kernel.status returns live daemon get_kernel_status snapshot and degrades cleanly on older daemons", async () => {
	let daemonStatusMode: "live" | "unknown_command" | "throw_unsupported" = "live";
	const receivedCommands: any[] = [];
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => {
			receivedCommands.push(cmd);
			if (cmd.type === "get_kernel_status") {
				if (daemonStatusMode === "unknown_command") {
					return { success: false, error: "Unknown command: get_kernel_status" };
				}
				if (daemonStatusMode === "throw_unsupported") {
					throw new Error("Daemon does not support get_kernel_status");
				}
				return {
					success: true,
					data: {
						state: "idle",
						pid: 4242,
						busy: false,
						queuedCount: 0,
						backgroundBashCount: 1,
						completedExecutions: 7,
					},
				};
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};
	const primaryConn = makeFakeConn("act-kstat");
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-kstat", fakeClient);

	// 1) Live daemon snapshot merged with local agent/tool state (LLM thinking while kernel is idle)
	primaryConn.emit({ type: "session_event", event: { type: "agent_start" } });
	primaryConn.emit({
		type: "session_event",
		event: { type: "tool_execution_start", toolCallId: "tc-web", toolName: "websearch" },
	});
	const liveStatus = (await bridge.handleRequest("kernel.status", { sessionId: "act-kstat" })) as any;
	assert.equal(liveStatus.state, "idle");
	assert.equal(liveStatus.pid, 4242);
	assert.equal(liveStatus.busy, false);
	assert.equal(liveStatus.backgroundBashCount, 1);
	assert.equal(liveStatus.completedExecutions, 7);
	assert.equal(liveStatus.kernelSource, "daemon");
	assert.equal(liveStatus.daemonStatusSupported, true);
	assert.equal(liveStatus.agentBusy, true);
	assert.equal(liveStatus.pythonBusy, false);
	assert.equal(liveStatus.activePythonToolCount, 0);
	assert.equal(liveStatus.activeToolCount, 1);
	assert.equal(liveStatus.activeSessionId, "act-kstat");
	assert.ok(receivedCommands.some((c) => c.type === "get_kernel_status" && c.activeSessionId === "act-kstat"));

	// 2) Older daemon returning unknown command degrades cleanly without throwing or disabling daemon execute_python
	daemonStatusMode = "unknown_command";
	primaryConn.emit({
		type: "session_event",
		event: { type: "tool_execution_start", toolCallId: "tc-py", toolName: "ipython", args: { code: "df.head()" } },
	});
	const degradedUnknown = (await bridge.handleRequest("kernel.status", { sessionId: "act-kstat" })) as any;
	assert.equal(degradedUnknown.daemonStatusSupported, false);
	assert.equal(degradedUnknown.kernelSource, "daemon");
	assert.equal(degradedUnknown.state, "executing");
	assert.equal(degradedUnknown.busy, true);
	assert.equal(degradedUnknown.activePythonToolCount, 1);
	assert.equal(degradedUnknown.activeExecution?.codePreview, "df.head()");
	assert.notEqual(b.primary.daemonPythonSupported, false, "unknown get_kernel_status must not disable execute_python");

	// 3) Thrown unsupported error also degrades cleanly
	daemonStatusMode = "throw_unsupported";
	primaryConn.emit({
		type: "session_event",
		event: { type: "tool_execution_end", toolCallId: "tc-py", toolName: "ipython" },
	});
	const degradedThrown = (await bridge.handleRequest("kernel.status", { sessionId: "act-kstat" })) as any;
	assert.equal(degradedThrown.daemonStatusSupported, false);
	assert.equal(degradedThrown.state, "idle");
	assert.equal(degradedThrown.busy, false);

	// 4) Fallback-isolated kernel reports entry.kernel running state without querying daemon
	b.primary.daemonPythonSupported = false;
	b.primary.kernel = { isRunning: true, shutdown: async () => {} };
	const countBeforeFallback = receivedCommands.length;
	const fallbackStatus = (await bridge.handleRequest("kernel.status", { sessionId: "act-kstat" })) as any;
	assert.equal(fallbackStatus.kernelSource, "fallback-isolated");
	assert.equal(fallbackStatus.state, "idle");
	assert.equal(fallbackStatus.busy, false);
	assert.equal(receivedCommands.length, countBeforeFallback);

	await bridge.dispose();
});

// ---------------------------------------------------------------------------
// 3. Streaming metadata forwarding, bridge-wide dedup, single-flight attach/watch,
//    and daemonRaw persistent UUID resolution
// ---------------------------------------------------------------------------

test("sessionWatch and attached connections forward activeSessionId, sequence, cursor, and meta on session.event", async () => {
	const primaryConn = makeFakeConn("act-root", { sessionId: "uuid-root" });
	let watchedHandle: { emit: (ev: any) => void } | undefined;
	(primaryConn as any).watchSession = async (_targetId: string) => {
		const wListeners = new Set<(ev: any) => void>();
		const handle = {
			emit(ev: any) {
				for (const fn of [...wListeners]) fn(ev);
			},
			subscribe(fn: (ev: any) => void) {
				wListeners.add(fn);
				return () => wListeners.delete(fn);
			},
			async close() {
				wListeners.clear();
			},
		};
		watchedHandle = handle;
		return handle;
	};

	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: { type: string }) => {
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{ id: "uuid-root", sessionId: "uuid-root", activeSessionId: "act-root", cwd: process.cwd() },
							{ id: "uuid-child", sessionId: "uuid-child", activeSessionId: "act-child", cwd: process.cwd() },
						],
					},
				};
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};

	const bridge = new DaemonBridge({
		toolUpdateCoalesceMs: 0,
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const pushed: Array<{ event: string; sessionId?: string; data: any }> = [];
	bridge.setEventSink((ev) => pushed.push(ev));

	const b = bridge as any;
	b.client = fakeClient;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-root", fakeClient);

	// Watch using persistent UUID; bridge must resolve canonical activeSessionId = "act-child".
	const watchRes: any = await bridge.handleRequest("session.watch", { sessionId: "uuid-child" });
	assert.equal(watchRes.watching, true);
	assert.ok(watchedHandle, "expected watchSession handle");

	// Watched event with sequence + cursor must carry activeSessionId: canonicalId, sequence, cursor, meta, watched: true.
	watchedHandle!.emit({
		type: "session_event",
		event: { type: "session_action_update", action: "running" },
		sequence: 42,
		cursor: { generation: "gen-child", sequence: 42 },
	});
	// Attached event with sequence + cursor must also preserve sequence, cursor, meta, activeSessionId.
	primaryConn.emit({
		type: "session_event",
		event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "hi" } },
		sequence: 7,
		cursor: { generation: "gen-root", sequence: 7 },
	});

	const watchedEv = pushed.find((p) => p.event === "session.event" && p.sessionId === "act-child");
	assert.ok(watchedEv, "expected watched session.event");
	assert.equal(watchedEv!.data.activeSessionId, "act-child");
	assert.equal(watchedEv!.data.watched, true);
	assert.equal(watchedEv!.data.sequence, 42);
	assert.deepEqual(watchedEv!.data.cursor, { generation: "gen-child", sequence: 42 });
	assert.deepEqual(watchedEv!.data.meta, { sequence: 42, cursor: { generation: "gen-child", sequence: 42 } });

	const primaryEv = pushed.find((p) => p.event === "session.event" && p.sessionId === "act-root");
	assert.ok(primaryEv, "expected primary session.event");
	assert.equal(primaryEv!.data.activeSessionId, "act-root");
	assert.equal(primaryEv!.data.sequence, 7);
	assert.deepEqual(primaryEv!.data.cursor, { generation: "gen-root", sequence: 7 });
	assert.deepEqual(primaryEv!.data.meta, { sequence: 7, cursor: { generation: "gen-root", sequence: 7 } });

	await bridge.dispose();
});

test("bridge-wide per-session dedup drops cross-path (generation, sequence) duplicates and interleaved lifecycle duplicates", async () => {
	const primaryConn = makeFakeConn("act-root", { sessionId: "uuid-root" });
	const secondConn = makeFakeConn("act-child", { sessionId: "uuid-child" });
	let watchedHandle: { emit: (ev: any) => void } | undefined;
	(primaryConn as any).watchSession = async (_targetId: string) => {
		const wListeners = new Set<(ev: any) => void>();
		const handle = {
			emit(ev: any) {
				for (const fn of [...wListeners]) fn(ev);
			},
			subscribe(fn: (ev: any) => void) {
				wListeners.add(fn);
				return () => wListeners.delete(fn);
			},
			async close() {
				wListeners.clear();
			},
		};
		watchedHandle = handle;
		return handle;
	};

	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: { type: string }) => {
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{ id: "uuid-root", sessionId: "uuid-root", activeSessionId: "act-root", cwd: process.cwd() },
							{ id: "uuid-child", sessionId: "uuid-child", activeSessionId: "act-child", cwd: process.cwd() },
						],
					},
				};
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};

	const bridge = new DaemonBridge({
		toolUpdateCoalesceMs: 0,
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async (_client, id) => (id === "act-child" ? secondConn : primaryConn) as any,
	});
	const pushed: Array<{ event: string; sessionId?: string; data: any }> = [];
	bridge.setEventSink((ev) => pushed.push(ev));

	const b = bridge as any;
	b.client = fakeClient;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-root", fakeClient);

	// 1) Watch child first and deliver seq 10 (gen-1) over watcher path.
	await bridge.handleRequest("session.watch", { sessionId: "act-child" });
	watchedHandle!.emit({
		type: "session_event",
		event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "hello" } },
		sequence: 10,
		cursor: { generation: "gen-1", sequence: 10 },
	});

	// 2) Attach child entry and replay the same (gen-1, seq 10) over the attached entry -> MUST DROP!
	await bridge.handleRequest("session.open", { activeSessionId: "act-child", setPrimary: false });
	secondConn.emit({
		type: "session_event",
		event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "hello" } },
		sequence: 10,
		cursor: { generation: "gen-1", sequence: 10 },
	});
	// Same sequence in a NEW generation ("gen-2") -> MUST PASS!
	secondConn.emit({
		type: "session_event",
		event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "new-gen" } },
		sequence: 10,
		cursor: { generation: "gen-2", sequence: 10 },
	});

	const childDeltas = pushed
		.filter((p) => p.event === "session.event" && p.sessionId === "act-child")
		.map((p) => p.data.event?.assistantMessageEvent?.delta);
	assert.deepEqual(childDeltas, ["hello", "new-gen"]);

	// 3) Bounded recentLifecycleSigs drops duplicate message_end even when tool_execution_start interleaves.
	const msgEnd = { type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "done" }] } };
	const toolStart = { type: "tool_execution_start", toolCallId: "tc-interleave", toolName: "bash" };
	primaryConn.emit({ type: "session_event", event: msgEnd });
	primaryConn.emit({ type: "session_event", event: toolStart });
	primaryConn.emit({ type: "session_event", event: msgEnd }); // duplicate after interleaved event -> MUST DROP!
	// Repeated unsequenced text_delta tokens are legitimate and MUST NOT be dropped.
	primaryConn.emit({
		type: "session_event",
		event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "la" } },
	});
	primaryConn.emit({
		type: "session_event",
		event: { type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "la" } },
	});

	const rootEvents = pushed.filter((p) => p.event === "session.event" && p.sessionId === "act-root");
	assert.equal(rootEvents.filter((p) => p.data.event?.type === "message_end").length, 1);
	assert.equal(rootEvents.filter((p) => p.data.event?.type === "tool_execution_start").length, 1);
	assert.equal(rootEvents.filter((p) => p.data.event?.type === "message_update").length, 2);

	await bridge.dispose();
});

test("single-flight attachInFlight shares attach across concurrent opens and blocks parallel sessionWatch; watchInFlight deduplicates concurrent watches", async () => {
	const primaryConn = makeFakeConn("act-root", { sessionId: "uuid-root" });
	const childConn = makeFakeConn("act-child", { sessionId: "uuid-child" });
	const watchCalls: string[] = [];
	let releaseWatch: (() => void) | undefined;
	(primaryConn as any).watchSession = async (targetId: string) => {
		watchCalls.push(targetId);
		if (targetId === "act-watch-only") {
			await new Promise<void>((resolve) => {
				releaseWatch = resolve;
			});
		}
		return {
			subscribe: () => () => {},
			close: async () => {},
		};
	};

	let attachCount = 0;
	let releaseChildAttach!: () => void;
	const childAttachStarted = new Promise<void>((resolve) => {
		const origResolve = resolve;
		(primaryConn as any)._notifyAttachStarted = origResolve;
	});

	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: { type: string }) => {
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{ id: "uuid-root", sessionId: "uuid-root", activeSessionId: "act-root", cwd: process.cwd() },
							{ id: "uuid-child", sessionId: "uuid-child", activeSessionId: "act-child", cwd: process.cwd() },
							{
								id: "uuid-watch",
								sessionId: "uuid-watch",
								activeSessionId: "act-watch-only",
								cwd: process.cwd(),
							},
						],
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
		attach: async (_client, id) => {
			if (id === "act-child") {
				attachCount++;
				(primaryConn as any)._notifyAttachStarted();
				await new Promise<void>((resolve) => {
					releaseChildAttach = resolve;
				});
				return childConn as any;
			}
			return primaryConn as any;
		},
	});

	const b = bridge as any;
	b.client = fakeClient;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-root", fakeClient);

	// Start two concurrent session.open calls for act-child.
	const open1 = bridge.handleRequest("session.open", { activeSessionId: "act-child", setPrimary: false });
	await childAttachStarted;
	const open2 = bridge.handleRequest("session.open", { activeSessionId: "act-child", setPrimary: false });

	// While attach is in flight, session.watch (by activeSessionId AND by persistent UUID) must NOT open a watcher.
	const watchByActive: any = await bridge.handleRequest("session.watch", { sessionId: "act-child" });
	const watchByUuid: any = await bridge.handleRequest("session.watch", { sessionId: "uuid-child" });
	assert.deepEqual(watchByActive, { watching: true, sessionId: "act-child", reusedPrimary: true });
	assert.deepEqual(watchByUuid, { watching: true, sessionId: "uuid-child", reusedPrimary: true });
	assert.equal(watchCalls.length, 0, "must not call watchSession while attachInFlight covers target session");

	releaseChildAttach();
	await Promise.all([open1, open2]);
	assert.equal(attachCount, 1, "concurrent session.open calls must share a single deps.attach");

	// Concurrent session.watch calls for an unattached session share watchInFlight -> only one watchSession call.
	const w1 = bridge.handleRequest("session.watch", { sessionId: "act-watch-only" });
	const w2 = bridge.handleRequest("session.watch", { sessionId: "uuid-watch" });
	// Yield microtasks so both list calls settle and enter watchInFlight.
	for (let i = 0; i < 10 && !releaseWatch; i++) {
		await Promise.resolve();
	}
	releaseWatch?.();
	const [w1Res, w2Res]: any[] = await Promise.all([w1, w2]);
	assert.equal(w1Res.watching, true);
	assert.equal(w2Res.watching, true);
	assert.deepEqual(watchCalls, ["act-watch-only"]);

	await bridge.dispose();
});

test("daemonRaw rewrites persistent UUID activeSessionId to canonical runtime activeSessionId", async () => {
	const sentCommands: Array<Record<string, unknown>> = [];
	const primaryConn = makeFakeConn("act-root-99", { sessionId: "01a2c670-1111-2222-3333-444444444444" });
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: Record<string, unknown> & { type: string }) => {
			sentCommands.push({ ...cmd });
			if (cmd.type === "list") {
				return {
					success: true,
					data: {
						sessions: [
							{
								id: "01a2c670-1111-2222-3333-444444444444",
								sessionId: "01a2c670-1111-2222-3333-444444444444",
								activeSessionId: "act-root-99",
								cwd: process.cwd(),
							},
							{
								id: "01a2c670-aaaa-bbbb-cccc-dddddddddddd",
								sessionId: "01a2c670-aaaa-bbbb-cccc-dddddddddddd",
								activeSessionId: "act-bg-77",
								cwd: process.cwd(),
							},
						],
					},
				};
			}
			if (cmd.type === "get_queue") {
				return { success: true, data: { activeSessionId: cmd.activeSessionId, queued: [] } };
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};

	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async () => primaryConn as any,
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.daemonReady = true;
	b.primary = b.registerSessionEntry(primaryConn, "act-root-99", fakeClient);
	await b.initialSync(b.primary);

	// 1) Attached session referenced by persistent UUID -> resolves directly via findEntryByAnySessionId (no list call).
	const resAttached: any = await bridge.handleRequest("daemon.get_queue", {
		activeSessionId: "01a2c670-1111-2222-3333-444444444444",
	});
	assert.equal(resAttached.activeSessionId, "act-root-99");
	assert.equal(sentCommands.filter((c) => c.type === "get_queue")[0]?.activeSessionId, "act-root-99");
	assert.equal(sentCommands.filter((c) => c.type === "list").length, 0);

	// 2) Unattached active session referenced by persistent UUID -> resolves via active summaries to act-bg-77.
	const resUnattached: any = await bridge.handleRequest("daemon.get_queue", {
		activeSessionId: "01a2c670-aaaa-bbbb-cccc-dddddddddddd",
	});
	assert.equal(resUnattached.activeSessionId, "act-bg-77");
	assert.equal(sentCommands.filter((c) => c.type === "get_queue")[1]?.activeSessionId, "act-bg-77");

	await bridge.dispose();
});
