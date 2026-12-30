import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { KernelBusyError, ReplKernelManager } from "../src/core/kernel/index.js";
import { createIpythonToolDefinition, type IpythonKernelProvisioner } from "../src/core/tools/ipython.js";

function resolveReplPython(): string | null {
	const candidates = [
		process.env.PRIME_AGENT_KERNEL_PYTHON,
		resolve(__dirname, "..", "..", "..", "prime-agent-runtime", ".venv", "Scripts", "python.exe"),
		resolve(__dirname, "..", "..", "..", "prime-agent-runtime", ".venv", "bin", "python"),
		join(homedir(), ".prime", "agent", "kernel-venv", "Scripts", "python.exe"),
		join(homedir(), ".prime", "agent", "kernel-venv", "bin", "python"),
	].filter((p): p is string => Boolean(p));
	for (const python of candidates) {
		if (!existsSync(python)) continue;
		const check = spawnSync(python, ["-c", "import rlm.repl"], { encoding: "utf8" });
		if (check.status === 0) return python;
	}
	return null;
}

const python = resolveReplPython();
// test-policy: allow conditional-or-disabled-test -- matches repl-kernel-execute.test.ts when no local Python kernel venv is installed
const describeIf = python ? describe : describe.skip;

describeIf("ReplKernelManager real runtime: sync interrupt, flood resilience, and failIfBusy", () => {
	let dir = "";
	let manager: ReplKernelManager | undefined;

	beforeEach(() => {
		dir = mkdtempSync(join(tmpdir(), "prime-agent-repl-win-interrupt-"));
	});

	afterEach(async () => {
		await manager?.shutdown({ snapshot: false, drainHostRequests: false });
		manager = undefined;
		if (dir) {
			rmSync(dir, { recursive: true, force: true });
			dir = "";
		}
	});

	it("interrupts a tight synchronous Python loop in <1s and keeps the kernel healthy", async () => {
		manager = new ReplKernelManager({ python: python!, cwd: dir });
		await manager.start();

		const controller = new AbortController();
		let resolveStarted!: () => void;
		const startedPromise = new Promise<void>((r) => {
			resolveStarted = r;
		});
		const loopPromise = manager.execute("print('LOOP_STARTED', flush=True)\nx = 0\nwhile True:\n    x += 1", {
			signal: controller.signal,
			onStream: (chunk) => {
				if (chunk.includes("LOOP_STARTED")) resolveStarted();
			},
		});

		await startedPromise;

		const tAbort = Date.now();
		controller.abort();
		const aborted = await loopPromise;
		const abortElapsedMs = Date.now() - tAbort;
		expect(aborted.status).toBe("aborted");
		expect(abortElapsedMs).toBeLessThan(1000);

		// Kernel stays completely healthy for subsequent cells without KernelBusyAfterInterruptError.
		const follow = await manager.execute("x > 0 and (2 + 2 == 4)");
		expect(follow.status).toBe("ok");
		expect(follow.result).toBe("True");
	});

	it("handles multi-megabyte stdout floods smoothly through ReplKernelManager and ipython tool", async () => {
		manager = new ReplKernelManager({
			python: python!,
			cwd: dir,
			env: {
				PRIME_AGENT_REPL_LOSSLESS_STREAM_CHARS: "65536",
				PRIME_AGENT_REPL_STREAM_BURST_MAX_CHARS: "8192",
				PRIME_AGENT_REPL_STREAM_BURST_WINDOW_MS: "40",
			},
		});
		await manager.start();

		const provisioner = {
			ensure: async () => manager!,
			kill: async () => manager!.kill(),
		} as unknown as IpythonKernelProvisioner;
		const tool = createIpythonToolDefinition(dir, { provisioner });

		const updates: string[] = [];
		const t0 = Date.now();
		const result = await tool.execute(
			"tc-real-flood",
			{
				code: [
					"print('FLOOD_HEAD_MARKER')",
					"for i in range(40000):",
					"    print('row', i, 'Z' * 60)",
					"print('FLOOD_TAIL_MARKER')",
				].join("\n"),
			},
			undefined,
			(partial) => {
				const b = partial.content[0];
				if (b?.type === "text") updates.push(b.text);
			},
			{} as never,
		);
		expect(Date.now() - t0).toBeLessThan(8000);
		expect(result.details?.status).toBe("ok");
		expect(result.details?.stdout).toContain("FLOOD_HEAD_MARKER");
		expect(updates.length).toBeGreaterThan(0);
		expect(updates.length).toBeLessThan(200);
		expect(updates.some((u) => u.includes("FLOOD_TAIL_MARKER"))).toBe(true);

		const follow = await manager.execute("100 + 23");
		expect(follow.status).toBe("ok");
		expect(follow.result).toBe("123");
	});

	it("aborts an active stdout flood fast with zero post-settlement onStream leaks", async () => {
		manager = new ReplKernelManager({
			python: python!,
			cwd: dir,
			env: {
				PRIME_AGENT_REPL_LOSSLESS_STREAM_CHARS: "16384",
				PRIME_AGENT_REPL_STREAM_BURST_MAX_CHARS: "4096",
				PRIME_AGENT_REPL_STREAM_BURST_WINDOW_MS: "40",
			},
		});
		await manager.start();

		const controller = new AbortController();
		let settled = false;
		let leaksAfterSettle = 0;
		let resolveSawOutput!: () => void;
		const sawOutputPromise = new Promise<void>((r) => {
			resolveSawOutput = r;
		});
		const floodPromise = manager.execute("i = 0\nwhile True:\n    i += 1\n    print('spam', i, 'Q' * 80)", {
			signal: controller.signal,
			onStream: () => {
				resolveSawOutput();
				if (settled) leaksAfterSettle++;
			},
		});

		await sawOutputPromise;

		const tAbort = Date.now();
		controller.abort();
		const res = await floodPromise;
		settled = true;
		expect(res.status).toBe("aborted");
		expect(Date.now() - tAbort).toBeLessThan(1500);

		// Executing a follow-up cell drains all protocol events from the aborted cell before completing.
		const follow = await manager.execute("40 + 2");
		expect(follow.status).toBe("ok");
		expect(follow.result).toBe("42");
		expect(leaksAfterSettle).toBe(0);
	});

	it("rejects failIfBusy immediately while a real Python cell is running without interrupting it", async () => {
		manager = new ReplKernelManager({ python: python!, cwd: dir });
		await manager.start();

		let resolveRunning!: () => void;
		const runningPromise = new Promise<void>((r) => {
			resolveRunning = r;
		});
		const slowCell = manager.execute("import time\nprint('RUNNING', flush=True)\ntime.sleep(0.35)\n'completed'", {
			onStream: (c) => {
				if (c.includes("RUNNING")) resolveRunning();
			},
		});
		await runningPromise;

		const t0 = Date.now();
		await expect(manager.execute("1 + 1", { failIfBusy: true })).rejects.toBeInstanceOf(KernelBusyError);
		expect(Date.now() - t0).toBeLessThan(150);

		// Running cell was NOT interrupted and finishes cleanly.
		const slowRes = await slowCell;
		expect(slowRes.status).toBe("ok");
		expect(slowRes.result).toBe("'completed'");
	});
});
