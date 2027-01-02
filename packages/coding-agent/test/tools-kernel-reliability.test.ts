import { EventEmitter } from "node:events";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ReplKernelManager } from "../src/core/kernel/index.js";
import { createLocalBashOperations } from "../src/core/tools/bash.js";
import { createEditToolDefinition, type EditOperations } from "../src/core/tools/edit.js";
import { applyEditsToNormalizedContent, fuzzyFindText } from "../src/core/tools/edit-diff.js";
import { IpythonKernelProvisioner } from "../src/core/tools/ipython.js";
import { processGroupHasLiveMember } from "../src/utils/child-process.js";
import { killProcessTree, killTrackedDetachedChildren } from "../src/utils/shell.js";

let tempDir = "";

function writeNodeRuntime(name: string, body: string): string {
	const scriptPath = join(tempDir, name);
	writeFileSync(
		scriptPath,
		`#!/usr/bin/env node
const fs = require("node:fs");
const readline = require("node:readline");
const emit = (event) => process.stdout.write(JSON.stringify(event) + "\\n");
${body}
`,
	);
	chmodSync(scriptPath, 0o755);
	return scriptPath;
}

describe("Batch 2G — Tools, Python Kernel Lifecycle & Runtime Bridge Reliability", () => {
	beforeEach(() => {
		tempDir = mkdtempSync(join(tmpdir(), "prime-agent-b2g-"));
	});

	afterEach(() => {
		if (tempDir) {
			rmSync(tempDir, { recursive: true, force: true });
			tempDir = "";
		}
	});

	describe("#1: Startup abort mid-restore and clean restore failure preserve on-disk snapshot", () => {
		it("does not wipe healthy on-disk snapshot when startup aborts/disposes mid-restore", async () => {
			const snapshotDir = join(tempDir, "snapshots");
			mkdirSync(snapshotDir, { recursive: true });
			const dillPath = join(snapshotDir, "kernel-state.dill");
			const manifestPath = join(snapshotDir, "kernel-state.json");
			writeFileSync(dillPath, "HEALTHY_SNAPSHOT_BYTES");
			writeFileSync(manifestPath, JSON.stringify({ savedNames: ["x"] }));

			let markRestoreStarted!: () => void;
			const restoreStartedPromise = new Promise<void>((resolve) => {
				markRestoreStarted = resolve;
			});
			const snapshotCalled = join(tempDir, "snapshot-called");
			const python = writeNodeRuntime(
				"mid-restore-runtime.cjs",
				`
emit({ event: "ready", protocol: 3, python: process.version });
let activeRestoreId = null;
const input = readline.createInterface({ input: process.stdin });
input.on("line", (line) => {
	const req = JSON.parse(line);
	if (req.type === "restore") {
		activeRestoreId = req.id;
		emit({ event: "host_request", id: "hr-restore-started", data: { type: "test.restore_started" } });
		return;
	}
	if (req.type === "interrupt") {
		if (activeRestoreId) {
			const id = activeRestoreId;
			activeRestoreId = null;
			emit({ event: "done", id, status: "error", reason: "interrupted" });
		}
		return;
	}
	if (req.type === "snapshot") {
		fs.writeFileSync(${JSON.stringify(snapshotCalled)}, "1");
		fs.writeFileSync(req.path, "CLOBBERED");
		emit({ event: "done", id: req.id, status: "ok", saved: [], skipped: [], bytes: 9 });
		return;
	}
	if (req.type === "shutdown") {
		if (activeRestoreId) {
			const id = activeRestoreId;
			activeRestoreId = null;
			emit({ event: "done", id, status: "error", reason: "interrupted" });
		}
		emit({ event: "done", id: req.id, status: "ok" });
		process.exit(0);
	}
});
`,
			);

			const provisioner = new IpythonKernelProvisioner(tempDir, {
				python,
				snapshotDir,
				hostHandlers: {
					"test.restore_started": () => {
						markRestoreStarted();
						return {};
					},
				},
			});
			const controller = new AbortController();
			const ensurePromise = provisioner.ensure(undefined, controller.signal);
			await restoreStartedPromise;

			// Abort while restoreState() is still in flight (default disposeSnapshot is true).
			controller.abort();
			await expect(ensurePromise).rejects.toThrow("Python execution aborted");
			await provisioner.dispose();

			expect(existsSync(snapshotCalled)).toBe(false);
			expect(readFileSync(dillPath, "utf8")).toBe("HEALTHY_SNAPSHOT_BYTES");
			expect(JSON.parse(readFileSync(manifestPath, "utf8"))).toEqual({ savedNames: ["x"] });
		});

		it("does not double-restore on bootstrap or wipe on-disk snapshot on dispose after clean restore failure", async () => {
			const snapshotDir = join(tempDir, "snapshots");
			mkdirSync(snapshotDir, { recursive: true });
			const dillPath = join(snapshotDir, "kernel-state.dill");
			const manifestPath = join(snapshotDir, "kernel-state.json");
			writeFileSync(dillPath, "HEALTHY_SNAPSHOT_BYTES");
			writeFileSync(manifestPath, JSON.stringify({ savedNames: ["important"] }));

			const restoreCountPath = join(tempDir, "restore-count");
			const snapshotCalled = join(tempDir, "snapshot-called");
			const python = writeNodeRuntime(
				"restore-fail-runtime.cjs",
				`
emit({ event: "ready", protocol: 3, python: process.version });
const input = readline.createInterface({ input: process.stdin });
input.on("line", (line) => {
	const req = JSON.parse(line);
	if (req.type === "restore") {
		fs.appendFileSync(${JSON.stringify(restoreCountPath)}, "1\\n");
		emit({ event: "done", id: req.id, status: "error", reason: "restore timed out" });
		return;
	}
	if (req.type === "execute") {
		emit({ event: "done", id: req.id, status: "ok" });
		return;
	}
	if (req.type === "snapshot") {
		fs.writeFileSync(${JSON.stringify(snapshotCalled)}, "1");
		fs.writeFileSync(req.path, "CLOBBERED");
		emit({ event: "done", id: req.id, status: "ok", saved: [], skipped: [], bytes: 9 });
		return;
	}
	if (req.type === "shutdown") {
		emit({ event: "done", id: req.id, status: "ok" });
		process.exit(0);
	}
});
`,
			);

			const provisioner = new IpythonKernelProvisioner(tempDir, { python, snapshotDir });
			const manager = await provisioner.ensure();
			expect(manager.isRunning).toBe(true);

			// Bootstrap must NOT have triggered a second redundant restore attempt.
			const restoreAttempts = readFileSync(restoreCountPath, "utf8").split("\n").filter(Boolean).length;
			expect(restoreAttempts).toBe(1);

			// Closing the session with zero user cells executed must preserve the on-disk snapshot.
			await provisioner.dispose({ snapshot: true });
			expect(existsSync(snapshotCalled)).toBe(false);
			expect(readFileSync(dillPath, "utf8")).toBe("HEALTHY_SNAPSHOT_BYTES");
		});
	});

	describe("#3: shutdown() preempts active cells when snapshot is disabled/skipped", () => {
		it("sends interrupt before shutdown when an execution is active and snapshot is false", async () => {
			const eventsLog = join(tempDir, "events.log");
			let markExecStarted!: () => void;
			const execStartedPromise = new Promise<void>((resolve) => {
				markExecStarted = resolve;
			});
			const python = writeNodeRuntime(
				"busy-shutdown-runtime.cjs",
				`
emit({ event: "ready", protocol: 3, python: process.version });
let activeId = null;
const input = readline.createInterface({ input: process.stdin });
input.on("line", (line) => {
	const req = JSON.parse(line);
	fs.appendFileSync(${JSON.stringify(eventsLog)}, req.type + "\\n");
	if (req.type === "execute") {
		activeId = req.id;
		emit({ event: "stdout", id: req.id, text: "EXEC_STARTED" });
		return;
	}
	if (req.type === "interrupt") {
		if (activeId) {
			const id = activeId;
			activeId = null;
			emit({ event: "error", id, ename: "KeyboardInterrupt", evalue: "", traceback: [] });
			emit({ event: "done", id, status: "error" });
		}
		return;
	}
	if (req.type === "shutdown") {
		// Only ack shutdown once the active cell has actually been interrupted.
		if (!activeId) {
			emit({ event: "done", id: req.id, status: "ok" });
			process.exit(0);
		}
	}
});
`,
			);

			const manager = new ReplKernelManager({ python, cwd: tempDir });
			const pendingExec = manager.execute("import time; time.sleep(60)", {
				onStream: (text) => {
					if (text.includes("EXEC_STARTED")) markExecStarted();
				},
			});
			pendingExec.catch(() => undefined);
			await execStartedPromise;

			const startedAt = Date.now();
			const cleanedUp = await manager.shutdown({ snapshot: false });
			const elapsedMs = Date.now() - startedAt;

			expect(cleanedUp).toBe(true);
			expect(elapsedMs).toBeLessThan(2000);
			const received = readFileSync(eventsLog, "utf8").split("\n").filter(Boolean);
			expect(received).toContain("interrupt");
			expect(received.indexOf("interrupt")).toBeLessThan(received.indexOf("shutdown"));
		});
	});

	describe("#4: IpythonKernelProvisioner.ensure() isolates per-caller AbortSignals", () => {
		it("aborting the first caller does not abort shared startup for concurrent callers", async () => {
			let releaseGate: () => void = () => {};
			const readyGate = new Promise<void>((resolve) => {
				releaseGate = resolve;
			});
			const spawnLog = join(tempDir, "spawns");
			const python = writeNodeRuntime(
				"shared-start-runtime.cjs",
				`
fs.appendFileSync(${JSON.stringify(spawnLog)}, "1\\n");
emit({ event: "ready", protocol: 3, python: process.version });
const input = readline.createInterface({ input: process.stdin });
input.on("line", (line) => {
	const req = JSON.parse(line);
	if (req.type === "execute") {
		emit({ event: "done", id: req.id, status: "ok" });
	} else if (req.type === "list_names") {
		emit({ event: "done", id: req.id, status: "ok", names: ["alpha"] });
	} else if (req.type === "shutdown") {
		emit({ event: "done", id: req.id, status: "ok" });
		process.exit(0);
	}
});
`,
			);

			const provisioner = new IpythonKernelProvisioner(tempDir, { python, readyGate });
			try {
				const ctrlA = new AbortController();
				const ctrlB = new AbortController();
				const progressA = vi.fn();
				const progressB = vi.fn();

				const callerA = provisioner.ensure(progressA, ctrlA.signal);
				const callerB = provisioner.ensure(progressB, ctrlB.signal);
				const lister = provisioner.listNamespaceNames();

				// First caller aborts before the kernel even starts.
				ctrlA.abort();
				await expect(callerA).rejects.toThrow("Python execution aborted");

				// Release readyGate: callerB and listNamespaceNames() must still succeed on the shared startup.
				releaseGate();
				const manager = await callerB;
				expect(manager.isRunning).toBe(true);
				expect(await lister).toEqual(["alpha"]);
				expect(readFileSync(spawnLog, "utf8").split("\n").filter(Boolean)).toHaveLength(1);
			} finally {
				await provisioner.dispose();
			}
		});

		it("aborts shared startup once every concurrent waiter has aborted", async () => {
			let releaseGate: () => void = () => {};
			const readyGate = new Promise<void>((resolve) => {
				releaseGate = resolve;
			});
			const spawnLog = join(tempDir, "spawns");
			const python = writeNodeRuntime(
				"aborted-all-runtime.cjs",
				`
fs.appendFileSync(${JSON.stringify(spawnLog)}, "1\\n");
emit({ event: "ready", protocol: 3, python: process.version });
`,
			);

			const provisioner = new IpythonKernelProvisioner(tempDir, { python, readyGate });
			const ctrlA = new AbortController();
			const ctrlB = new AbortController();
			const callerA = provisioner.ensure(undefined, ctrlA.signal);
			const callerB = provisioner.ensure(undefined, ctrlB.signal);

			ctrlA.abort();
			await expect(callerA).rejects.toThrow("Python execution aborted");
			ctrlB.abort();
			await expect(callerB).rejects.toThrow("Python execution aborted");

			releaseGate();
			await provisioner.dispose();
			expect(existsSync(spawnLog)).toBe(false);
			expect(provisioner.manager).toBeUndefined();
		});

		it("starts a fresh kernel when a new caller joins while an earlier caller-aborted startup is unwinding", async () => {
			let markFirstRestoreStarted!: () => void;
			const firstRestoreStarted = new Promise<void>((resolve) => {
				markFirstRestoreStarted = resolve;
			});
			let releaseFirstShutdown!: () => void;
			const firstShutdownGate = new Promise<void>((resolve) => {
				releaseFirstShutdown = resolve;
			});
			const snapshotDir = join(tempDir, "snapshots-rejoin");
			mkdirSync(snapshotDir, { recursive: true });
			writeFileSync(join(snapshotDir, "kernel-state.dill"), "STATE");
			writeFileSync(join(snapshotDir, "kernel-state.json"), JSON.stringify({ savedNames: ["k"] }));
			const spawnCounter = join(tempDir, "rejoin-spawns");

			const python = writeNodeRuntime(
				"rejoin-after-abort-runtime.cjs",
				`
const count = fs.existsSync(${JSON.stringify(spawnCounter)})
	? Number(fs.readFileSync(${JSON.stringify(spawnCounter)}, "utf8")) + 1
	: 1;
fs.writeFileSync(${JSON.stringify(spawnCounter)}, String(count));
emit({ event: "ready", protocol: 3, python: process.version });
let activeRestoreId = null;
let pendingShutdownId = null;
const input = readline.createInterface({ input: process.stdin });
input.on("line", (line) => {
	const req = JSON.parse(line);
	if (req.type === "restore") {
		if (count === 1) {
			activeRestoreId = req.id;
			emit({ event: "host_request", id: "hr-first-restore", data: { type: "test.first_restore" } });
			return;
		}
		emit({ event: "done", id: req.id, status: "ok", restored: ["k"], failed: [] });
		return;
	}
	if (req.type === "interrupt") {
		if (activeRestoreId) {
			const id = activeRestoreId;
			activeRestoreId = null;
			emit({ event: "done", id, status: "error", reason: "interrupted" });
		}
		return;
	}
	if (req.type === "execute") {
		emit({ event: "done", id: req.id, status: "ok" });
		return;
	}
	if (req.type === "shutdown") {
		if (count === 1) {
			pendingShutdownId = req.id;
			emit({ event: "host_request", id: "hr-first-shutdown", data: { type: "test.hold_shutdown" } });
			return;
		}
		emit({ event: "done", id: req.id, status: "ok" });
		process.exit(0);
	}
	if (req.type === "host_reply" && req.id === "hr-first-shutdown") {
		emit({ event: "done", id: pendingShutdownId, status: "ok" });
		process.exit(0);
	}
});
`,
			);

			let shutdownEntered!: () => void;
			const shutdownEnteredPromise = new Promise<void>((resolve) => {
				shutdownEntered = resolve;
			});
			const provisioner = new IpythonKernelProvisioner(tempDir, {
				python,
				snapshotDir,
				hostHandlers: {
					"test.first_restore": () => {
						markFirstRestoreStarted();
						return {};
					},
					"test.hold_shutdown": async () => {
						shutdownEntered();
						await firstShutdownGate;
						return {};
					},
				},
			});
			try {
				const ctrlA = new AbortController();
				const callerA = provisioner.ensure(undefined, ctrlA.signal);
				await firstRestoreStarted;
				ctrlA.abort();
				await expect(callerA).rejects.toThrow("Python execution aborted");
				await shutdownEnteredPromise;

				// Caller B arrives while startup #1 is still tearing down; it must wait and start #2 cleanly.
				const callerB = provisioner.ensure();
				releaseFirstShutdown();
				const client = await callerB;
				expect(client.isRunning).toBe(true);
				expect(Number(readFileSync(spawnCounter, "utf8"))).toBe(2);
			} finally {
				releaseFirstShutdown();
				await provisioner.dispose({ snapshot: false });
			}
		});
	});

	describe("#5: edit tool holds withFileMutationQueue lock across in-flight writeFile on abort", () => {
		it("does not allow a second queued edit to run while an aborted edit's writeFile is still in flight", async () => {
			const filePath = join(tempDir, "target.txt");
			writeFileSync(filePath, "line1\nline2\n");

			let write1Started!: () => void;
			const write1StartedPromise = new Promise<void>((resolve) => {
				write1Started = resolve;
			});
			let finishWrite1!: () => void;
			const write1Gate = new Promise<void>((resolve) => {
				finishWrite1 = resolve;
			});

			const events: string[] = [];
			let writeCount = 0;
			let fileContent = "line1\nline2\n";
			const operations: EditOperations = {
				access: async () => {
					events.push("access");
				},
				readFile: async () => {
					events.push("read");
					return Buffer.from(fileContent, "utf8");
				},
				writeFile: async (_p, content) => {
					const call = ++writeCount;
					events.push(`write${call}:start`);
					if (call === 1) {
						write1Started();
						await write1Gate;
					}
					fileContent = content;
					events.push(`write${call}:end`);
				},
			};

			const editTool = createEditToolDefinition(tempDir, { operations });
			const ctrl1 = new AbortController();

			const edit1 = editTool.execute(
				"edit-1",
				{ path: filePath, edits: [{ oldText: "line1", newText: "LINE1" }] },
				ctrl1.signal,
			);
			const edit2 = editTool.execute("edit-2", {
				path: filePath,
				edits: [{ oldText: "line2", newText: "LINE2" }],
			});

			await write1StartedPromise;
			// Abort edit1 mid-writeFile.
			ctrl1.abort();

			// Yield microtasks and a full I/O turn; edit2 MUST NOT start reading/writing while write1 is in flight!
			for (let i = 0; i < 6; i += 1) await Promise.resolve();
			await new Promise<void>((resolve) => setImmediate(resolve));
			expect(events).toEqual(["access", "read", "write1:start"]);

			// Release write1; edit1 settles as aborted, and only THEN does edit2 run sequentially.
			finishWrite1();
			await expect(edit1).rejects.toThrow("Operation aborted");
			const result2 = await edit2;
			expect(result2.content[0]?.type === "text" ? result2.content[0].text : "").toContain("Successfully replaced");
			expect(events).toEqual([
				"access",
				"read",
				"write1:start",
				"write1:end",
				"access",
				"read",
				"write2:start",
				"write2:end",
			]);
			expect(fileContent).toBe("LINE1\nLINE2\n");
		});
	});

	describe("#6: ReplKernelManager.restart() deadlock prevention and re-bootstrap", () => {
		it("does not deadlock when shutdown({ snapshot: true }) races restart() awaiting an active cell", async () => {
			let markExecStarted!: () => void;
			const execStartedPromise = new Promise<void>((resolve) => {
				markExecStarted = resolve;
			});
			const snapshotSaved = join(tempDir, "snapshot-saved");
			const snapshotPath = join(tempDir, "state.dill");
			const manifestPath = join(tempDir, "state.json");
			const python = writeNodeRuntime(
				"restart-shutdown-race.cjs",
				`
emit({ event: "ready", protocol: 3, python: process.version });
let activeId = null;
const input = readline.createInterface({ input: process.stdin });
input.on("line", (line) => {
	const req = JSON.parse(line);
	if (req.type === "execute") {
		activeId = req.id;
		emit({ event: "stdout", id: req.id, text: "EXEC_STARTED" });
		return;
	}
	if (req.type === "interrupt") {
		if (activeId) {
			const id = activeId;
			activeId = null;
			emit({ event: "error", id, ename: "KeyboardInterrupt", evalue: "", traceback: [] });
			emit({ event: "done", id, status: "error" });
		}
		return;
	}
	if (req.type === "snapshot") {
		fs.writeFileSync(${JSON.stringify(snapshotSaved)}, "1");
		fs.writeFileSync(req.path, "FINAL_SNAPSHOT");
		emit({ event: "done", id: req.id, status: "ok", saved: ["x"], skipped: [], bytes: 14 });
		return;
	}
	if (req.type === "shutdown") {
		emit({ event: "done", id: req.id, status: "ok" });
		process.exit(0);
	}
});
`,
			);

			const manager = new ReplKernelManager({
				python,
				cwd: tempDir,
				snapshot: { path: snapshotPath, manifestPath },
			});
			const pendingExec = manager.execute("slow()", {
				onStream: (text) => {
					if (text.includes("EXEC_STARTED")) markExecStarted();
				},
			});
			pendingExec.catch(() => undefined);
			await execStartedPromise;

			// Queue restart() behind active cell, then start shutdown({ snapshot: true }) before cell ends.
			const restartPromise = manager.restart();
			await Promise.resolve();
			const startedAt = Date.now();
			const shutdownPromise = manager.shutdown({ snapshot: true });

			const [shutdownWon] = await Promise.all([shutdownPromise, restartPromise]);
			const elapsedMs = Date.now() - startedAt;

			expect(shutdownWon).toBe(true);
			expect(elapsedMs).toBeLessThan(2000);
			expect(existsSync(snapshotSaved)).toBe(true);
			expect(readFileSync(snapshotPath, "utf8")).toBe("FINAL_SNAPSHOT");
			expect(manager.isRunning).toBe(false);
		});

		it("re-runs bootstrapCode on the fresh kernel after clean restart()", async () => {
			const python = writeNodeRuntime(
				"restart-bootstrap-runtime.cjs",
				`
emit({ event: "ready", protocol: 3, python: process.version });
let bootstrapped = false;
const input = readline.createInterface({ input: process.stdin });
input.on("line", (line) => {
	const req = JSON.parse(line);
	if (req.type === "execute") {
		if (req.code === "INIT_BOOTSTRAP") {
			bootstrapped = true;
			emit({ event: "done", id: req.id, status: "ok" });
			return;
		}
		if (req.code === "CHECK_BOOTSTRAP") {
			emit({ event: "stdout", id: req.id, text: bootstrapped ? "bootstrapped" : "missing" });
			emit({ event: "done", id: req.id, status: "ok" });
			return;
		}
		emit({ event: "done", id: req.id, status: "ok" });
		return;
	}
	if (req.type === "shutdown") {
		emit({ event: "done", id: req.id, status: "ok" });
		process.exit(0);
	}
});
`,
			);

			const manager = new ReplKernelManager({
				python,
				cwd: tempDir,
				bootstrapCode: "INIT_BOOTSTRAP",
			});
			try {
				await manager.execute("INIT_BOOTSTRAP");
				await manager.restart();
				expect(manager.getStatusSnapshot().state).toBe("idle");
				const result = await manager.execute("CHECK_BOOTSTRAP", { failIfBusy: true });
				expect(result.status).toBe("ok");
				expect(result.stdout).toBe("bootstrapped");
			} finally {
				await manager.shutdown();
			}
		});
	});

	describe("#8: createLocalBashOperations keeps tracking detached process group with live descendants", () => {
		// test-policy: allow conditional-or-disabled-test -- Windows has no POSIX detached process-group signaling
		it.skipIf(process.platform === "win32")(
			"retains detached process group tracking after shell leader exits until descendants die",
			async () => {
				const sockPath = join(tempDir, "bg.sock");
				let markBgConnected!: () => void;
				const bgConnected = new Promise<void>((resolve) => {
					markBgConnected = resolve;
				});
				let markBgClosed!: () => void;
				const bgClosed = new Promise<void>((resolve) => {
					markBgClosed = resolve;
				});
				const server = createServer((socket) => {
					markBgConnected();
					socket.once("close", () => markBgClosed());
				});
				await new Promise<void>((resolve, reject) => {
					server.once("error", reject);
					server.listen(sockPath, resolve);
				});

				const pidFile = join(tempDir, "bg.pid");
				const ops = createLocalBashOperations();
				let bgPid = 0;
				try {
					const bgScript = `require("node:net").connect(${JSON.stringify(sockPath)}).ref()`;
					const result = await ops.exec(
						`${JSON.stringify(process.execPath)} -e ${JSON.stringify(bgScript)} >/dev/null 2>&1 & echo $! > "${pidFile}"`,
						tempDir,
						{ onData: () => {} },
					);
					expect(result.exitCode).toBe(0);
					bgPid = Number(readFileSync(pidFile, "utf8").trim());
					expect(bgPid).toBeGreaterThan(0);
					await bgConnected;

					// The background child outlived the shell leader and must still be alive.
					expect(() => process.kill(bgPid, 0)).not.toThrow();

					// Parent shutdown cleanup (killTrackedDetachedChildren) must still know about this
					// process group and kill the surviving descendant instead of leaking it.
					killTrackedDetachedChildren();

					await bgClosed;
					expect(processGroupHasLiveMember(bgPid)).toBe(false);
				} finally {
					server.close();
					if (bgPid > 0) {
						killProcessTree(bgPid);
					}
				}
			},
		);
	});

	describe("#11: edit-diff whitespace-only oldText handling", () => {
		it("does not silently insert into 0- or 1-char files when whitespace-only oldText is absent", () => {
			for (const needle of ["   ", "\t", "\u00A0"]) {
				expect(fuzzyFindText("", needle).found).toBe(false);
				expect(fuzzyFindText("a", needle).found).toBe(false);
				expect(() => applyEditsToNormalizedContent("", [{ oldText: needle, newText: "X" }], "f.txt")).toThrow(
					/Could not find the exact text/,
				);
				expect(() => applyEditsToNormalizedContent("a", [{ oldText: needle, newText: "X" }], "f.txt")).toThrow(
					/Could not find the exact text/,
				);
				expect(() => applyEditsToNormalizedContent("abcdef", [{ oldText: needle, newText: "X" }], "f.txt")).toThrow(
					/Could not find the exact text/,
				);
			}
		});

		it("replaces a unique exact single-line whitespace oldText and detects exact duplicates", () => {
			const res = applyEditsToNormalizedContent("a\n   \nb", [{ oldText: "   ", newText: "X" }], "f.txt");
			expect(res.newContent).toBe("a\nX\nb");

			expect(() =>
				applyEditsToNormalizedContent("a\n   \nb\n   \nc", [{ oldText: "   ", newText: "X" }], "f.txt"),
			).toThrow(/Found 2 occurrences/);
		});
	});

	describe("#13: executeInner idle wakeup on writeLine error and wireChild poisoning on malformed frames", () => {
		it("immediately wakes activeExecutionIdleWaiters when writeLine rejects", async () => {
			const manager = new ReplKernelManager({ cwd: tempDir });
			const internals = manager as unknown as {
				state: string;
				writeLine: (req: Record<string, unknown>) => Promise<void>;
				waitForActiveExecutionToClear: (signal: AbortSignal | undefined, timeoutMs: number) => Promise<boolean>;
				executeInner: (
					req: Record<string, unknown> & { type: string },
					code: string,
					opts: Record<string, unknown>,
					started: number,
				) => Promise<unknown>;
			};
			internals.state = "running";
			let rejectWrite!: (err: Error) => void;
			internals.writeLine = () =>
				new Promise<void>((_resolve, reject) => {
					rejectWrite = reject;
				});

			const execPromise = internals.executeInner({ type: "execute", code: "x = 1" }, "x = 1", {}, Date.now());
			const waitStart = Date.now();
			const idlePromise = internals.waitForActiveExecutionToClear(undefined, 5000);

			rejectWrite(new Error("write EPIPE"));
			await expect(execPromise).rejects.toThrow("write EPIPE");
			await expect(idlePromise).resolves.toBe(true);
			expect(Date.now() - waitStart).toBeLessThan(200);
		});

		it("poisons stdout stream on malformed JSON, non-object, and invalid-schema frames during teardown/startup", () => {
			for (const badLine of ["not-json\n", "42\n", '{"event":"unknown_kind"}\n']) {
				const manager = new ReplKernelManager({ cwd: tempDir });
				const internals = manager as unknown as {
					state: string;
					teardownInFlight: number;
					child: unknown;
					wireChild: (child: unknown) => void;
					handleEvent: (event: Record<string, unknown>) => void;
				};
				const stdout = new EventEmitter();
				const child = Object.assign(new EventEmitter(), {
					stdin: Object.assign(new EventEmitter(), { destroyed: false, destroy: vi.fn() }),
					stdout: Object.assign(stdout, { destroy: vi.fn() }),
					stderr: Object.assign(new EventEmitter(), { destroy: vi.fn() }),
					exitCode: null,
					signalCode: null,
					kill: vi.fn(() => true),
				});
				internals.state = "running";
				internals.teardownInFlight = 1; // Causes failProtocolFrame to return early without clearing child.
				internals.child = child;
				const handleSpy = vi.spyOn(internals, "handleEvent");
				internals.wireChild(child);

				// Send malformed frame followed by valid frames in the same chunk and a later chunk.
				stdout.emit("data", Buffer.from(`${badLine}{"event":"stdout","id":"c1","text":"after-same-chunk"}\n`));
				stdout.emit("data", Buffer.from('{"event":"stdout","id":"c1","text":"after-next-chunk"}\n'));

				expect(handleSpy).not.toHaveBeenCalled();
			}
		});
	});
});
