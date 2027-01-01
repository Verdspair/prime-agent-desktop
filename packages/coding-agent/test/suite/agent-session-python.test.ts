import { afterEach, describe, expect, it, vi } from "vitest";
import type { AgentSessionRuntime } from "../../src/core/agent-session-runtime.js";
import type { KernelClient } from "../../src/core/kernel/index.js";
import { InProcessAgentConnection } from "../../src/modes/agent-connection/in-process-agent-connection.js";
import { createHarness, type Harness } from "./harness.js";

function deferred<T>() {
	let resolve!: (value: T) => void;
	const promise = new Promise<T>((r) => {
		resolve = r;
	});
	return { promise, resolve };
}

describe("AgentSession.runUserPython", () => {
	const harnesses: Harness[] = [];

	afterEach(() => {
		while (harnesses.length > 0) harnesses.pop()?.cleanup();
	});

	it("executes in the session kernel, emits streaming events, and leaves model context untouched", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		const execute = vi.fn(
			async (_code: string, opts?: { onStream?: (chunk: string, name: "stdout" | "stderr") => void }) => {
				opts?.onStream?.("partial", "stdout");
				return {
					stdout: "partialdone",
					stderr: "",
					result: "42",
					status: "ok" as const,
					durationMs: 3,
				};
			},
		);
		const ensure = vi.fn(async () => ({ execute }) as unknown as KernelClient);
		Reflect.set(harness.session, "_ipythonKernelProvisioner", { ensure });

		const beforeCount = harness.session.messages.length;
		const result = await harness.session.runUserPython("print('hi')");

		expect(result.status).toBe("ok");
		expect(result.result).toBe("42");
		expect(ensure).toHaveBeenCalledOnce();
		expect(execute.mock.calls[0]?.[0]).toBe("print('hi')");
		expect(harness.session.messages).toHaveLength(beforeCount);
		expect(harness.eventsOfType("user_python_start")).toHaveLength(1);
		expect(harness.eventsOfType("user_python_output")).toEqual([
			{ type: "user_python_output", chunk: "partial", name: "stdout", runId: undefined },
		]);
		expect(harness.eventsOfType("user_python_end")).toHaveLength(1);
	});

	it("suppresses user_python events when silent and queues concurrent runs", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		const gate = deferred<{ stdout: string; stderr: string; status: "ok"; durationMs: number }>();
		const started = deferred<void>();
		const execute = vi.fn(async () => {
			started.resolve();
			return gate.promise;
		});
		const ensure = vi.fn(async () => ({ execute }) as unknown as KernelClient);
		Reflect.set(harness.session, "_ipythonKernelProvisioner", { ensure });

		const first = harness.session.runUserPython("await rlm.bash('x')", { runId: "r1" });
		await started.promise;
		const second = harness.session.runUserPython("x = 1", { silent: true });
		gate.resolve({ stdout: "ok", stderr: "", status: "ok", durationMs: 1 });
		await Promise.all([first, second]);
		expect(execute).toHaveBeenCalledTimes(2);

		const eventsBeforeSilent = harness.events.length;
		const silent = await harness.session.runUserPython("x = 2", { silent: true });
		expect(silent.status).toBe("ok");
		expect(harness.events.length).toBe(eventsBeforeSilent);
		expect(harness.eventsOfType("user_python_end")[0]?.runId).toBe("r1");
	});

	it("returns an error result when the Python kernel is unavailable", async () => {
		const harness = await createHarness();
		harnesses.push(harness);
		Reflect.set(harness.session, "_ipythonKernelProvisioner", undefined);
		const result = await harness.session.runUserPython("1 + 1");
		expect(result.status).toBe("error");
		expect(result.error?.evalue).toContain("not available");
		expect(harness.eventsOfType("user_python_end")).toHaveLength(1);
		expect(harness.events.every((event) => event.type !== "agent_start")).toBe(true);
	});

	it("enforces timeoutMs with structured TimeoutError, scopes abortUserPython by runId, and handles pre-registration aborts", async () => {
		vi.useFakeTimers();
		try {
			const harness = await createHarness();
			harnesses.push(harness);
			const started = new Map<string, ReturnType<typeof deferred<void>>>();
			const signals = new Map<string, AbortSignal>();
			const execute = vi.fn((code: string, opts: { signal?: AbortSignal }) => {
				if (opts.signal) signals.set(code, opts.signal);
				started.get(code)?.resolve();
				if (code === "fast") {
					return Promise.resolve({ stdout: "ok", stderr: "", status: "ok" as const, durationMs: 1 });
				}
				return new Promise((resolve) => {
					opts.signal?.addEventListener("abort", () =>
						resolve(
							code === "timed-kb" || code === "cell-kb"
								? {
										stdout: "",
										stderr: "",
										status: "aborted" as const,
										error: { ename: "KeyboardInterrupt", evalue: "", traceback: ["KeyboardInterrupt\n"] },
										durationMs: 1,
									}
								: { stdout: "", stderr: "", status: "aborted" as const, durationMs: 1 },
						),
					);
				});
			});
			Reflect.set(harness.session, "_ipythonKernelProvisioner", {
				ensure: async () => ({ execute }) as unknown as KernelClient,
			});

			// Timeout aborts cleanly and reports TimeoutError via InProcessAgentConnection as well.
			const conn = new InProcessAgentConnection({
				session: harness.session,
				setRebindSession: () => {},
			} as unknown as AgentSessionRuntime);
			started.set("timed", deferred<void>());
			const timedRun = conn.runUserPython("timed", { silent: true, runId: "r-time", timeoutMs: 250 });
			await started.get("timed")!.promise;
			await vi.advanceTimersByTimeAsync(249);
			expect(signals.get("timed")?.aborted).toBe(false);
			await vi.advanceTimersByTimeAsync(1);
			const timedResult = await timedRun;
			expect(signals.get("timed")?.aborted).toBe(true);
			expect(timedResult.status).toBe("aborted");
			expect(timedResult.error?.ename).toBe("TimeoutError");

			// Timeout overrides a kernel-injected KeyboardInterrupt with TimeoutError, while explicit abort preserves it.
			started.set("timed-kb", deferred<void>());
			const timedKbRun = harness.session.runUserPython("timed-kb", {
				silent: true,
				runId: "r-time-kb",
				timeoutMs: 100,
			});
			await started.get("timed-kb")!.promise;
			await vi.advanceTimersByTimeAsync(100);
			const timedKbResult = await timedKbRun;
			expect(timedKbResult.status).toBe("aborted");
			expect(timedKbResult.error?.ename).toBe("TimeoutError");

			started.set("cell-kb", deferred<void>());
			const kbRun = harness.session.runUserPython("cell-kb", { silent: true, runId: "r-kb" });
			await started.get("cell-kb")!.promise;
			harness.session.abortUserPython("r-kb");
			const kbResult = await kbRun;
			expect(kbResult.status).toBe("aborted");
			expect(kbResult.error?.ename).toBe("KeyboardInterrupt");

			// Invalid timeoutMs values are ignored and fast runs clean up timers without aborting.
			for (const bad of [0, -5, Number.NaN, Number.POSITIVE_INFINITY]) {
				const fast = await harness.session.runUserPython("fast", { silent: true, timeoutMs: bad });
				expect(fast.status).toBe("ok");
			}

			// Scoped abortUserPython(runId) aborts only the matching run; omitted runId aborts remaining runs.
			started.set("cell-a", deferred<void>());
			started.set("cell-b", deferred<void>());
			const runA = harness.session.runUserPython("cell-a", { silent: true, runId: "run-a" });
			const runB = harness.session.runUserPython("cell-b", { silent: true, runId: "run-b" });
			await Promise.all([started.get("cell-a")!.promise, started.get("cell-b")!.promise]);
			await conn.abortUserPython("run-a");
			const resA = await runA;
			expect(resA.status).toBe("aborted");
			expect(resA.error).toBeUndefined();
			expect(signals.get("cell-a")?.aborted).toBe(true);
			expect(signals.get("cell-b")?.aborted).toBe(false);
			await conn.abortUserPython();
			expect((await runB).status).toBe("aborted");
			expect(signals.get("cell-b")?.aborted).toBe(true);

			// Pre-registration abortUserPython(runId) cancels before kernel execute is ever called.
			const callsBefore = execute.mock.calls.length;
			harness.session.abortUserPython("pre-aborted");
			const preRes = await harness.session.runUserPython("never-runs", { silent: true, runId: "pre-aborted" });
			expect(preRes.status).toBe("aborted");
			expect(execute.mock.calls.length).toBe(callsBefore);
		} finally {
			vi.useRealTimers();
		}
	});
});
