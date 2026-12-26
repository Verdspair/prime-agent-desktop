import { afterEach, describe, expect, it, vi } from "vitest";
import type { KernelClient } from "../../src/core/kernel/index.js";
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
});
