import { afterEach, describe, expect, it, vi } from "vitest";
import {
	KernelBusyError,
	type KernelClient,
	type KernelSentAgentMessage,
	ReplKernelManager,
} from "../src/core/kernel/index.js";
import { createIpythonToolDefinition, type IpythonKernelProvisioner } from "../src/core/tools/ipython.js";
import type { ActiveSessionState } from "../src/modes/daemon/active-session-state.js";
import { bindActiveSessionState } from "../src/modes/daemon/daemon-extension-binding.js";
import type { DaemonOutbound } from "../src/modes/daemon/daemon-protocol.js";
import { createHarness, type Harness } from "./suite/harness.js";

interface ManagerInternals {
	state: "idle" | "starting" | "running" | "shutdown";
	activeExecution?: { requestId: string; settled: boolean };
	lastCellCode?: string;
	pendingRebootstrap?: boolean;
	protocolRepairPromise?: Promise<void>;
	child: {
		killed: boolean;
		exitCode: number | null;
		signalCode: NodeJS.Signals | null;
		stdin: { destroy: () => void };
		stdout: { destroy: () => void };
		stderr: { destroy: () => void };
		kill: (signal?: NodeJS.Signals) => boolean;
	};
	writeLine: (request: Record<string, unknown>) => Promise<void>;
	handleEvent: (event: Record<string, unknown>) => void;
	scheduleSnapshot: () => void;
}

function createRunningMockManager(writeLine: (request: Record<string, unknown>) => Promise<void>) {
	const manager = new ReplKernelManager({ python: "python" });
	const internals = manager as unknown as ManagerInternals;
	internals.state = "running";
	internals.child = {
		killed: false,
		exitCode: null,
		signalCode: null,
		stdin: { destroy: vi.fn() },
		stdout: { destroy: vi.fn() },
		stderr: { destroy: vi.fn() },
		kill: vi.fn(() => true),
	};
	internals.writeLine = writeLine;
	return { manager, internals };
}

async function waitForCalls(fn: ReturnType<typeof vi.fn>, count: number): Promise<void> {
	for (let i = 0; i < 50 && fn.mock.calls.length < count; i++) {
		await Promise.resolve();
	}
	expect(fn.mock.calls.length).toBeGreaterThanOrEqual(count);
}

describe("Track 1 streaming, failIfBusy, queue abort, and event coalescing", () => {
	const harnesses: Harness[] = [];

	afterEach(() => {
		vi.useRealTimers();
		while (harnesses.length > 0) harnesses.pop()?.cleanup();
	});

	it("keeps ReplKernelManager onStream alive via bounded throttling past maxChars and stops completely after settled", async () => {
		vi.useFakeTimers();
		const writeLine = vi.fn(async () => {});
		const { manager, internals } = createRunningMockManager(writeLine);

		const streamed: Array<{ name: "stdout" | "stderr"; text: string }> = [];
		const execPromise = manager.execute("flood()", {
			maxOutputChars: 100,
			onStream: (text, name) => streamed.push({ name, text }),
		});
		await waitForCalls(writeLine, 1);
		const reqId = internals.activeExecution!.requestId;

		// Within maxOutputChars: exact lossless streaming.
		internals.handleEvent({ event: "stdout", id: reqId, text: "A".repeat(60) });
		expect(streamed).toEqual([{ name: "stdout", text: "A".repeat(60) }]);

		// Cross maxOutputChars + flood 2,000 rapid frames within one throttle window.
		internals.handleEvent({ event: "stdout", id: reqId, text: "B".repeat(80) });
		for (let i = 0; i < 2000; i++) {
			internals.handleEvent({ event: "stdout", id: reqId, text: `line-${i}-${"X".repeat(40)}\n` });
		}
		internals.handleEvent({ event: "stdout", id: reqId, text: "FINAL_LIVE_TAIL\n" });

		// Even with 2,000 rapid frames past maxChars, onStream was NOT called 2,000 times.
		expect(streamed.length).toBeLessThan(20);

		// Advancing timers delivers the coalesced rolling tail while still running.
		await vi.advanceTimersByTimeAsync(100);
		expect(streamed.some((s) => s.text.includes("FINAL_LIVE_TAIL"))).toBe(true);

		// Finish execution; final stdout respects maxOutputChars cleanly.
		internals.handleEvent({ event: "done", id: reqId, status: "ok" });
		const result = await execPromise;
		expect(result.stdout).toContain("A".repeat(60) + "B".repeat(40));
		expect(result.stdout).toContain("[... output truncated at 100 chars ...]");

		// Test post-settlement gating after forceAbort: ZERO onStream calls fire once settled === true.
		const controller = new AbortController();
		const lateStreamed: string[] = [];
		const lateMessages: KernelSentAgentMessage[] = [];
		const abortedPromise = manager.execute("while True: print('x')", {
			signal: controller.signal,
			onStream: (chunk) => lateStreamed.push(chunk),
			onLateSentAgentMessage: (msg) => lateMessages.push(msg),
		});
		await waitForCalls(writeLine, 2);
		const abortReqId = internals.activeExecution!.requestId;
		internals.handleEvent({ event: "stdout", id: abortReqId, text: "before-abort" });
		expect(lateStreamed).toEqual(["before-abort"]);

		controller.abort();
		await vi.advanceTimersByTimeAsync(1000);
		await expect(abortedPromise).resolves.toMatchObject({ status: "aborted" });
		expect(internals.activeExecution?.settled).toBe(true);

		// Late stdout/stderr frames for the settled execution must NEVER invoke onStream.
		for (let i = 0; i < 500; i++) {
			internals.handleEvent({ event: "stdout", id: abortReqId, text: `late-${i}` });
			internals.handleEvent({ event: "stderr", id: abortReqId, text: `late-err-${i}` });
		}
		await vi.advanceTimersByTimeAsync(200);
		expect(lateStreamed).toEqual(["before-abort"]);

		// Clean up activeExecution via late done.
		internals.handleEvent({ event: "done", id: abortReqId, status: "error" });
		expect(internals.activeExecution).toBeUndefined();
	});

	it("rejects immediately with KernelBusyError when failIfBusy is true without touching queue or sending interrupt", async () => {
		const writeLine = vi.fn(async () => {});
		const { manager, internals } = createRunningMockManager(writeLine);

		const cell1 = manager.execute("long_cell()");
		await waitForCalls(writeLine, 1);
		const reqId1 = internals.activeExecution!.requestId;

		// Active execution -> failIfBusy rejects immediately with typed KernelBusyError.
		let caught: unknown;
		try {
			await manager.execute("probe()", { failIfBusy: true });
		} catch (err) {
			caught = err;
		}
		expect(caught).toBeInstanceOf(KernelBusyError);
		expect((caught as Error).name).toBe("KernelBusyError");
		expect((caught as Error).message).toBe("Kernel is busy executing another cell");
		// No interrupt frame and no second execute frame sent!
		expect(writeLine).toHaveBeenCalledTimes(1);

		// Pending rebootstrap -> failIfBusy also rejects immediately.
		internals.handleEvent({ event: "done", id: reqId1, status: "ok" });
		await cell1;

		internals.pendingRebootstrap = true;
		await expect(manager.execute("probe()", { failIfBusy: true })).rejects.toBeInstanceOf(KernelBusyError);
		internals.pendingRebootstrap = false;

		// Protocol repair in flight -> failIfBusy also rejects immediately.
		let resolveRepair!: () => void;
		internals.protocolRepairPromise = new Promise<void>((r) => {
			resolveRepair = r;
		});
		await expect(manager.execute("probe()", { failIfBusy: true })).rejects.toBeInstanceOf(KernelBusyError);
		internals.protocolRepairPromise = undefined;
		resolveRepair();

		// Idle kernel -> failIfBusy executes normally.
		const idleCell = manager.execute("1 + 1", { failIfBusy: true });
		await waitForCalls(writeLine, 2);
		internals.handleEvent({ event: "result", id: internals.activeExecution!.requestId, text: "2" });
		internals.handleEvent({ event: "done", id: internals.activeExecution!.requestId, status: "ok" });
		await expect(idleCell).resolves.toMatchObject({ status: "ok", result: "2" });
	});

	it("aborts a queued caller immediately without blocking or deadlocking later callers", async () => {
		const writeLine = vi.fn<(request: Record<string, unknown>) => Promise<void>>(async () => {});
		const { manager, internals } = createRunningMockManager(writeLine);

		const cellA = manager.execute("cell_a()");
		await waitForCalls(writeLine, 1);
		const reqIdA = internals.activeExecution!.requestId;

		const controllerB = new AbortController();
		const cellB = manager.execute("cell_b()", { signal: controllerB.signal });
		const cellC = manager.execute("cell_c()");

		// Abort queued cell B while cell A is still running.
		controllerB.abort();
		await expect(cellB).resolves.toMatchObject({ status: "aborted" });
		// No interrupt should have been sent for cell A!
		expect(writeLine.mock.calls.some((c) => (c[0] as { type?: string }).type === "interrupt")).toBe(false);
		expect(writeLine).toHaveBeenCalledTimes(1);

		// Finish cell A -> cell C immediately takes the kernel and runs cleanly.
		internals.handleEvent({ event: "done", id: reqIdA, status: "ok" });
		await expect(cellA).resolves.toMatchObject({ status: "ok" });

		await waitForCalls(writeLine, 2);
		expect(writeLine.mock.calls[1]?.[0]).toMatchObject({ type: "execute", code: "cell_c()" });
		const reqIdC = internals.activeExecution!.requestId;
		internals.handleEvent({ event: "done", id: reqIdC, status: "ok" });
		await expect(cellC).resolves.toMatchObject({ status: "ok" });
	});

	it("skips lastCellCode and scheduleSnapshot when skipLastCellCode and skipSnapshot are set", async () => {
		const writeLine = vi.fn(async () => {});
		const { manager, internals } = createRunningMockManager(writeLine);
		const snapshotSpy = vi.spyOn(internals, "scheduleSnapshot");

		const c1 = manager.execute("user_code = 1");
		await waitForCalls(writeLine, 1);
		internals.handleEvent({ event: "done", id: internals.activeExecution!.requestId, status: "ok" });
		await c1;
		expect(internals.lastCellCode).toBe("user_code = 1");
		expect(snapshotSpy).toHaveBeenCalledTimes(1);

		const probe = manager.execute("inspector_probe()", { skipSnapshot: true, skipLastCellCode: true });
		await waitForCalls(writeLine, 2);
		internals.handleEvent({ event: "done", id: internals.activeExecution!.requestId, status: "ok" });
		await probe;
		expect(internals.lastCellCode).toBe("user_code = 1");
		expect(snapshotSpy).toHaveBeenCalledTimes(1);
	});

	it("throttles and coalesces ipython tool onUpdate chunks and cleans up timers on abort", async () => {
		vi.useFakeTimers();
		let triggerStream!: (chunk: string) => void;
		let finishExec!: (status?: "ok" | "aborted") => void;
		const mockClient = {
			execute: vi.fn((_code: string, opts?: { onStream?: (chunk: string, name: "stdout" | "stderr") => void }) => {
				triggerStream = (chunk: string) => opts?.onStream?.(chunk, "stdout");
				return new Promise((resolve) => {
					finishExec = (status = "ok") => resolve({ stdout: "done", stderr: "", status, durationMs: 5 });
				});
			}),
		} as unknown as KernelClient;
		const provisioner = {
			ensure: vi.fn(async () => mockClient),
			kill: vi.fn(async () => {}),
		} as unknown as IpythonKernelProvisioner;

		const tool = createIpythonToolDefinition(process.cwd(), { provisioner });
		const updates: string[] = [];
		const execPromise = tool.execute(
			"tc-1",
			{ code: "print('flood')" },
			undefined,
			(partial) => {
				const block = partial.content[0];
				if (block?.type === "text") updates.push(block.text);
			},
			{} as never,
		);
		await Promise.resolve();
		await Promise.resolve();

		// Blast 5,000 rapid chunks within a single window.
		for (let i = 0; i < 5000; i++) {
			triggerStream(`chunk-${i}-${"Y".repeat(40)}\n`);
		}
		triggerStream("FINAL_CHUNK\n");
		// Leading flush fires once; everything else in the window coalesces!
		expect(updates.length).toBeLessThanOrEqual(2);

		await vi.advanceTimersByTimeAsync(100);
		expect(updates.length).toBeLessThanOrEqual(3);
		expect(updates[updates.length - 1]).toContain("FINAL_CHUNK");
		expect(updates[updates.length - 1]!.length).toBeLessThanOrEqual(17 * 1024);

		finishExec("ok");
		await execPromise;

		// Abort cleanup: pending buffered chunk must NOT flush after abort.
		const controller = new AbortController();
		const abortUpdates: string[] = [];
		const abortPromise = tool.execute(
			"tc-2",
			{ code: "while True: pass" },
			controller.signal,
			(partial) => {
				const block = partial.content[0];
				if (block?.type === "text") abortUpdates.push(block.text);
			},
			{} as never,
		);
		await Promise.resolve();
		await Promise.resolve();

		triggerStream("first");
		triggerStream("buffered-second");
		expect(abortUpdates).toEqual(["first"]);
		controller.abort();
		await vi.advanceTimersByTimeAsync(200);
		expect(abortUpdates).toEqual(["first"]);
		finishExec("aborted");
		await abortPromise;
	});

	it("coalesces rapid tool_execution_update events in AgentSession._agentEventQueue and throttles runUserPython", async () => {
		const harness = await createHarness();
		harnesses.push(harness);

		// Pause _agentEventQueue with a manual gate, then blast 10,000 tool_execution_update events.
		let releaseGate!: () => void;
		const gate = new Promise<void>((r) => {
			releaseGate = r;
		});
		Reflect.set(harness.session, "_agentEventQueue", gate);

		const handleAgentEvent = Reflect.get(harness.session, "_handleAgentEvent") as (ev: unknown) => void;
		handleAgentEvent({
			type: "tool_execution_start",
			toolCallId: "tc-flood",
			toolName: "ipython",
			args: { code: "x" },
		});
		for (let i = 0; i < 10_000; i++) {
			handleAgentEvent({
				type: "tool_execution_update",
				toolCallId: "tc-flood",
				toolName: "ipython",
				args: { code: "x" },
				partialResult: { content: [{ type: "text", text: `u-${i}` }], details: { status: "ok" } },
			});
		}
		handleAgentEvent({
			type: "tool_execution_end",
			toolCallId: "tc-flood",
			toolName: "ipython",
			result: { content: [{ type: "text", text: "done" }], details: {} },
			isError: false,
		});

		const t0 = Date.now();
		releaseGate();
		await (Reflect.get(harness.session, "_agentEventQueue") as Promise<void>);
		expect(Date.now() - t0).toBeLessThan(1000);

		const toolEvents = harness.events.filter(
			(e) =>
				e.type === "tool_execution_start" || e.type === "tool_execution_update" || e.type === "tool_execution_end",
		);
		expect(toolEvents.map((e) => e.type)).toEqual([
			"tool_execution_start",
			"tool_execution_update",
			"tool_execution_end",
		]);
		const updateEvent = toolEvents[1] as Extract<(typeof toolEvents)[number], { type: "tool_execution_update" }>;
		expect(updateEvent.partialResult.content[0].text).toBe("u-9999");

		// Test runUserPython failIfBusy forwarding, silent flags, and non-silent output throttling.
		const execute = vi.fn(
			async (
				_code: string,
				opts?: {
					failIfBusy?: boolean;
					skipSnapshot?: boolean;
					skipLastCellCode?: boolean;
					onStream?: (chunk: string, name: "stdout" | "stderr") => void;
				},
			) => {
				if (opts?.failIfBusy) {
					throw new KernelBusyError();
				}
				for (let i = 0; i < 3000; i++) {
					opts?.onStream?.(`py-${i}\n`, "stdout");
				}
				opts?.onStream?.("PY_FINAL\n", "stdout");
				return { stdout: "ok", stderr: "", status: "ok" as const, durationMs: 2 };
			},
		);
		Reflect.set(harness.session, "_ipythonKernelProvisioner", { ensure: vi.fn(async () => ({ execute })) });

		const busyResult = await harness.session.runUserPython("probe()", { silent: true, failIfBusy: true });
		expect(busyResult.status).toBe("error");
		expect(busyResult.error?.ename).toBe("KernelBusyError");
		expect(busyResult.error?.evalue).toBe("Kernel is busy executing another cell");
		expect(execute.mock.calls[0]?.[1]).toMatchObject({
			failIfBusy: true,
			skipSnapshot: true,
			skipLastCellCode: true,
		});

		const streamResult = await harness.session.runUserPython("flood()", { runId: "r-flood" });
		expect(streamResult.status).toBe("ok");
		const pyOutputs = harness.eventsOfType("user_python_output");
		expect(pyOutputs.length).toBeGreaterThanOrEqual(1);
		expect(pyOutputs.length).toBeLessThan(20);
		expect(pyOutputs.some((e) => e.chunk.includes("PY_FINAL"))).toBe(true);
	});

	it("slims args on broadcast tool_execution_update while preserving args on tool_execution_start and in-process subscribers", async () => {
		const harness = await createHarness();
		harnesses.push(harness);

		const outbound: DaemonOutbound[] = [];
		const inProcess: unknown[] = [];
		harness.session.subscribe((ev) => inProcess.push(ev));

		const state = {
			activeSessionId: "active-slim-tool",
			runtime: {
				session: harness.session,
				setRuntimeEnvScope: vi.fn(),
				setSubagentRuntimeHost: vi.fn(),
				setRebindSession: vi.fn(),
			},
			clients: new Set(),
			pendingAttaches: 0,
			extensionUiRequests: new Map(),
			eventGeneration: "gen-1",
			lastEventSequence: 0,
		} as unknown as ActiveSessionState;

		await bindActiveSessionState(state, {
			broadcast: (_state, message) => outbound.push(message),
			shutdown: () => {},
		});

		const hugeArgs = { code: "print('x')\n".repeat(5000) };
		const emitSession = Reflect.get(harness.session, "_emit") as (ev: unknown) => void;
		emitSession.call(harness.session, {
			type: "tool_execution_start",
			toolCallId: "tc-big",
			toolName: "ipython",
			args: hugeArgs,
		});
		emitSession.call(harness.session, {
			type: "tool_execution_update",
			toolCallId: "tc-big",
			toolName: "ipython",
			args: hugeArgs,
			partialResult: { content: [{ type: "text", text: "chunk" }], details: { status: "ok" } },
		});

		const wireStart = outbound.find(
			(m): m is Extract<DaemonOutbound, { type: "session_event" }> =>
				m.type === "session_event" && m.event.type === "tool_execution_start",
		);
		const wireUpdate = outbound.find(
			(m): m is Extract<DaemonOutbound, { type: "session_event" }> =>
				m.type === "session_event" && m.event.type === "tool_execution_update",
		);
		expect(wireStart).toBeDefined();
		expect((wireStart!.event as { args?: unknown }).args).toEqual(hugeArgs);
		expect(wireUpdate).toBeDefined();
		expect("args" in wireUpdate!.event).toBe(false);
		expect((wireUpdate!.event as { partialResult?: unknown }).partialResult).toEqual({
			content: [{ type: "text", text: "chunk" }],
			details: { status: "ok" },
		});

		// In-process subscribers still see full args.
		const localUpdate = inProcess.find(
			(e): e is { type: string; args?: unknown } =>
				typeof e === "object" && e !== null && (e as { type?: string }).type === "tool_execution_update",
		);
		expect(localUpdate?.args).toEqual(hugeArgs);
	});
});
