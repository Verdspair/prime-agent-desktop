import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type Server } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { probeDaemonVersion } from "../src/cli/daemon-launch.js";
import * as orphanProcessModule from "../src/core/orphan-process-journal.js";
import * as sessionLease from "../src/core/session-lease.js";
import { AgentDaemon } from "../src/modes/daemon/daemon-mode.js";
import type { SessionSummary } from "../src/modes/daemon/daemon-session-list.js";
import { isWindowsNamedPipePath } from "../src/modes/daemon/daemon-socket.js";
import { DaemonSupervisor, WORKER_ADOPTION_PROBE_TIMEOUT_MS } from "../src/modes/daemon/daemon-supervisor.js";
import { DaemonWorkerProbeTimeoutError } from "../src/modes/daemon/daemon-worker-client.js";
import { createDeferred } from "./suite/scheduling.js";

const tempPaths: string[] = [];
const openServers: Server[] = [];

function createTempDir(prefix: string): string {
	const dir = mkdtempSync(join(tmpdir(), prefix));
	tempPaths.push(dir);
	return dir;
}

function makeSocketPath(root: string, name: string): string {
	return process.platform === "win32"
		? `\\\\.\\pipe\\prime-test-${name}-${randomUUID().slice(0, 8)}`
		: join(root, `${name}.sock`);
}

async function bindUnixSocketIfPosix(socketPath: string): Promise<boolean> {
	if (isWindowsNamedPipePath(socketPath)) {
		return false;
	}
	const server = createServer();
	await new Promise<void>((resolveListen, rejectListen) => {
		server.once("error", rejectListen);
		server.listen(socketPath, () => {
			server.off("error", rejectListen);
			resolveListen();
		});
	});
	openServers.push(server);
	return true;
}

function writeDeadDescriptor(options: {
	descriptorDir: string;
	workerId: string;
	pid: number;
	processStartId?: string;
	socketPath: string;
	supervisorSocketPath: string;
	sessionFile: string;
	sessionDir: string;
	ownerClientId?: string;
}): { descriptorPath: string; recoveryJournalPath: string; orphanJournalPath: string } {
	const descriptorPath = join(options.descriptorDir, `${options.workerId}.json`);
	const recoveryJournalPath = join(options.descriptorDir, `${options.workerId}.recovery.jsonl`);
	const orphanJournalPath = join(options.descriptorDir, `${options.workerId}.orphans.jsonl`);
	const now = new Date().toISOString();
	writeFileSync(
		descriptorPath,
		`${JSON.stringify(
			{
				version: 2,
				workerId: options.workerId,
				pid: options.pid,
				...(options.processStartId !== undefined ? { processStartId: options.processStartId } : {}),
				...(options.ownerClientId !== undefined ? { ownerClientId: options.ownerClientId } : {}),
				socketPath: options.socketPath,
				recoveryJournalPath,
				orphanProcessJournalPath: orphanJournalPath,
				supervisorSocketPath: options.supervisorSocketPath,
				authenticationToken: `tok-${options.workerId}`,
				workerInstanceId: `inst-${options.workerId}`,
				rootActiveSessionId: `active-${options.workerId}`,
				rootSessionId: `sess-${options.workerId}`,
				sessionFile: options.sessionFile,
				sessionDir: options.sessionDir,
				createdAt: now,
				updatedAt: now,
				lifecycle: "ready",
				createCommand: { type: "create", sessionPath: options.sessionFile },
				consecutiveFailures: 0,
			},
			null,
			2,
		)}
`,
	);
	return { descriptorPath, recoveryJournalPath, orphanJournalPath };
}

afterEach(async () => {
	while (openServers.length > 0) {
		const server = openServers.pop()!;
		await new Promise<void>((resolveClose) => {
			try {
				server.close(() => resolveClose());
			} catch {
				resolveClose();
			}
		});
	}
	vi.restoreAllMocks();
	vi.useRealTimers();
	vi.unstubAllEnvs();
	sessionLease.clearWindowsProcessStartIdCache();
	while (tempPaths.length > 0) {
		rmSync(tempPaths.pop()!, { recursive: true, force: true });
	}
});

describe("dead daemon-worker metadata and stale socket cleanup", () => {
	it("retires dead-on-startup resident worker immediately (0ms) and removes descriptor, journals, stale POSIX socket, and sessionFileCovered", async () => {
		const root = createTempDir("prime-pr9-dead-startup-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "dead-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-dead");
		const hadSocketFile = await bindUnixSocketIfPosix(workerSocketPath);

		const { descriptorPath, recoveryJournalPath, orphanJournalPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-dead",
			pid: 999_999,
			processStartId: "ps:old-dead",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});
		writeFileSync(
			recoveryJournalPath,
			`${JSON.stringify({
				version: 1,
				activeSessionId: "active-worker-dead",
				sessionId: "sess-worker-dead",
				sessionFile,
				busy: false,
				operation: "closed:shutdown",
				recordedAt: new Date().toISOString(),
			})}
`,
		);
		writeFileSync(orphanJournalPath, "");

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			connectWorker: ReturnType<typeof vi.fn>;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			workers: Map<string, { descriptor: { lifecycle: string }; summaries: Map<string, unknown> }>;
			sessionFileCovered(path: string): boolean;
			handleList(
				client: unknown,
				command: { id: string; type: "list" },
			): Promise<{ success: boolean; data?: { sessions?: SessionSummary[] } }>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {});
		const connectSpy = vi.spyOn(internals, "connectWorker");

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-dead")!;
		expect(internals.sessionFileCovered(sessionFile)).toBe(true);
		expect(existsSync(workerSocketPath)).toBe(hadSocketFile);

		let settledAtZeroMs = false;
		const adoptPromise = internals.adoptOrRecoverWorker(worker).then(() => {
			settledAtZeroMs = true;
		});
		await vi.advanceTimersByTimeAsync(0);
		expect(settledAtZeroMs).toBe(true);
		await adoptPromise;
		expect(connectSpy).not.toHaveBeenCalled();
		expect(internals.workers.has("worker-dead")).toBe(false);
		expect(existsSync(descriptorPath)).toBe(false);
		expect(existsSync(recoveryJournalPath)).toBe(false);
		expect(existsSync(orphanJournalPath)).toBe(false);
		expect(existsSync(workerSocketPath)).toBe(false);
		expect(internals.sessionFileCovered(sessionFile)).toBe(false);
		const listRes = await internals.handleList({ id: "c1" }, { id: "l1", type: "list" });
		expect(listRes.data?.sessions ?? []).toEqual([]);
		expect(vi.getTimerCount()).toBe(0);
	});

	it("skips connectWorker immediately (0ms) for a recycled-PID dead descriptor and retires it", async () => {
		const root = createTempDir("prime-pr9-recycled-pid-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "recycled-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-recycled");

		const currentStartId = sessionLease.getProcessStartId(process.pid);
		expect(currentStartId).toBeDefined();
		const staleStartId = `stale-start-id-${randomUUID()}`;
		expect(staleStartId).not.toBe(currentStartId);

		const { descriptorPath, recoveryJournalPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-recycled",
			pid: process.pid,
			processStartId: staleStartId,
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});
		writeFileSync(recoveryJournalPath, "");

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			connectWorker(worker: unknown, timeoutMs?: number): Promise<void>;
			recoverUncertainWorkerOperations(worker: unknown): Promise<void>;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			workers: Map<string, unknown>;
			sessionFileCovered(path: string): boolean;
		};
		internals.assertRecoveryAllowed = vi.fn(async () => {});
		const connectSpy = vi.spyOn(internals, "connectWorker").mockImplementation(async () => {
			throw new DaemonWorkerProbeTimeoutError("Timed out connecting to daemon session worker: ENOENT");
		});
		const recoverOpsSpy = vi.spyOn(internals, "recoverUncertainWorkerOperations");

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-recycled")!;

		let settledAtZeroMs = false;
		const adoptPromise = internals.adoptOrRecoverWorker(worker).then(() => {
			settledAtZeroMs = true;
		});
		await vi.advanceTimersByTimeAsync(0);
		expect(settledAtZeroMs).toBe(true);
		await adoptPromise;
		expect(connectSpy).not.toHaveBeenCalled();
		expect(recoverOpsSpy).toHaveBeenCalledOnce();
		expect(internals.workers.has("worker-recycled")).toBe(false);
		expect(existsSync(descriptorPath)).toBe(false);
		expect(existsSync(recoveryJournalPath)).toBe(false);
		expect(internals.sessionFileCovered(sessionFile)).toBe(false);
	});

	it("does not stall supervisor startup / probeDaemonVersion hello behind a recycled-PID dead descriptor", async () => {
		const root = createTempDir("prime-pr9-startup-recycled-");
		const descriptorDir = join(root, "workers");
		const registryDir = join(root, "registry");
		mkdirSync(descriptorDir, { recursive: true });
		mkdirSync(registryDir, { recursive: true });
		const sessionFile = join(root, "recycled-boot.jsonl");
		writeFileSync(sessionFile, "");
		vi.stubEnv("PRIME_AGENT_INTERNAL_DAEMON_SUPERVISOR_REGISTRY_DIR", registryDir);

		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-recycled-missing");
		const staleStartId = `stale-boot-id-${randomUUID()}`;
		const { descriptorPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-recycled-boot",
			pid: process.pid,
			processStartId: staleStartId,
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});

		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			listen(): Promise<void>;
			cleanupSupervisorResources(): Promise<void>;
			workers: Map<string, unknown>;
		};
		const originalListen = internals.listen.bind(supervisor);
		let probePromise: ReturnType<typeof probeDaemonVersion> | undefined;
		vi.spyOn(internals, "listen").mockImplementation(async () => {
			await originalListen();
			probePromise = probeDaemonVersion(supervisorSocketPath, 2_000);
		});

		try {
			await supervisor.start();
			expect(probePromise).toBeDefined();
			const probe = await probePromise!;
			expect(probe.status).toBe("current");
			expect(internals.workers.has("worker-recycled-boot")).toBe(false);
			expect(existsSync(descriptorPath)).toBe(false);
		} finally {
			await internals.cleanupSupervisorResources();
		}
	});

	it.each([
		{
			name: "missing processStartId on live pid",
			processStartId: undefined as string | undefined,
			mockStartIdUndefined: false,
			mockEperm: false,
		},
		{
			name: "transient getProcessStartId outage",
			processStartId: "ps:live-worker",
			mockStartIdUndefined: true,
			mockEperm: false,
		},
		{
			name: "EPERM on pid probe with unverifiable start id",
			processStartId: "ps:other-user",
			mockStartIdUndefined: true,
			mockEperm: true,
		},
	])(
		"fails closed without deleting descriptor when processIdentity is unknown ($name)",
		async ({ processStartId, mockStartIdUndefined, mockEperm }) => {
			const root = createTempDir("prime-pr9-unknown-");
			const descriptorDir = join(root, "workers");
			mkdirSync(descriptorDir, { recursive: true });
			const sessionFile = join(root, "unknown-session.jsonl");
			writeFileSync(sessionFile, "");
			const supervisorSocketPath = makeSocketPath(root, "supervisor");
			const workerSocketPath = makeSocketPath(root, "worker-unknown");
			const { descriptorPath } = writeDeadDescriptor({
				descriptorDir,
				workerId: "worker-unknown",
				pid: process.pid,
				processStartId,
				socketPath: workerSocketPath,
				supervisorSocketPath,
				sessionFile,
				sessionDir: root,
			});

			if (mockStartIdUndefined) {
				vi.spyOn(sessionLease, "getProcessStartId").mockReturnValue(undefined);
			}
			if (mockEperm) {
				const realKill = process.kill.bind(process);
				vi.spyOn(process, "kill").mockImplementation(((pid: number, signal?: string | number) => {
					if (pid === process.pid && signal === 0) {
						throw Object.assign(new Error("EPERM"), { code: "EPERM" });
					}
					return realKill(pid, signal as never);
				}) as typeof process.kill);
			}

			vi.useFakeTimers();
			const supervisor = new DaemonSupervisor(supervisorSocketPath, {
				descriptorDir,
				defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
			});
			const internals = supervisor as unknown as {
				loadWorkerDescriptors(): void;
				adoptOrRecoverWorker(worker: unknown): Promise<void>;
				connectWorker(worker: unknown, timeoutMs?: number): Promise<void>;
				deleteWorkerDescriptor(worker: unknown): void;
				assertRecoveryAllowed: ReturnType<typeof vi.fn>;
				workers: Map<
					string,
					{ descriptor: { lifecycle: string }; intentionalStop: boolean; recovery?: Promise<void> }
				>;
			};
			internals.assertRecoveryAllowed = vi.fn(async () => {});
			const connectSpy = vi.spyOn(internals, "connectWorker").mockImplementation(async () => {
				throw new DaemonWorkerProbeTimeoutError("Timed out waiting for daemon worker hello");
			});
			const deleteSpy = vi.spyOn(internals, "deleteWorkerDescriptor");

			internals.loadWorkerDescriptors();
			const worker = internals.workers.get("worker-unknown")!;
			await internals.adoptOrRecoverWorker(worker);

			expect(connectSpy).toHaveBeenCalledWith(worker, WORKER_ADOPTION_PROBE_TIMEOUT_MS);
			// Advance past all three recoverWorker retry delays to verify recovery also fails closed.
			const pendingRecovery = worker.recovery;
			await vi.advanceTimersByTimeAsync(6_500);
			await pendingRecovery;
			worker.intentionalStop = true;

			expect(deleteSpy).not.toHaveBeenCalled();
			expect(existsSync(descriptorPath)).toBe(true);
			expect(internals.workers.has("worker-unknown")).toBe(true);
			expect(worker.descriptor.lifecycle).toBe("recovering");
		},
	);

	it("records prime-agent.worker_recovery via catalog.markInterrupted strictly before deleting dead-on-startup files", async () => {
		const root = createTempDir("prime-pr9-recovery-order-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "interrupted-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-busy-dead");
		const { descriptorPath, recoveryJournalPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-busy-dead",
			pid: 999_999,
			processStartId: "ps:dead",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});
		writeFileSync(
			recoveryJournalPath,
			`${JSON.stringify({
				version: 1,
				activeSessionId: "active-worker-busy-dead",
				sessionId: "sess-worker-busy-dead",
				sessionFile,
				busy: true,
				operation: "tool_execution",
				recordedAt: new Date().toISOString(),
			})}
`,
		);

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const order: string[] = [];
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			deleteWorkerDescriptor(worker: unknown): void;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			catalog: { start: ReturnType<typeof vi.fn>; markInterrupted: ReturnType<typeof vi.fn> };
			workers: Map<string, unknown>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {});
		internals.catalog = {
			start: vi.fn(async () => {
				order.push("catalog.start");
			}),
			markInterrupted: vi.fn(async () => {
				order.push("catalog.markInterrupted");
				expect(existsSync(descriptorPath)).toBe(true);
				expect(existsSync(recoveryJournalPath)).toBe(true);
			}),
		};
		const originalDelete = internals.deleteWorkerDescriptor.bind(supervisor);
		vi.spyOn(internals, "deleteWorkerDescriptor").mockImplementation((target) => {
			order.push("deleteWorkerDescriptor");
			originalDelete(target);
		});

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-busy-dead")!;
		const adoptPromise = internals.adoptOrRecoverWorker(worker);
		await vi.advanceTimersByTimeAsync(0);
		await adoptPromise;

		expect(internals.catalog.markInterrupted).toHaveBeenCalledWith(sessionFile, "active-worker-busy-dead", [
			"tool_execution",
		]);
		expect(order).toEqual(["catalog.start", "catalog.markInterrupted", "deleteWorkerDescriptor"]);
		expect(existsSync(descriptorPath)).toBe(false);
		expect(existsSync(recoveryJournalPath)).toBe(false);
		expect(internals.workers.has("worker-busy-dead")).toBe(false);
	});

	it("preserves descriptor and recovery journal when catalog.start() fails during crash recovery", async () => {
		const root = createTempDir("prime-pr9-catalog-fail-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "catalog-fail-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-cat-fail");
		const { descriptorPath, recoveryJournalPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-cat-fail",
			pid: 999_999,
			processStartId: "ps:dead",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});
		writeFileSync(
			recoveryJournalPath,
			`${JSON.stringify({
				version: 1,
				activeSessionId: "active-worker-cat-fail",
				sessionId: "sess-worker-cat-fail",
				sessionFile,
				busy: true,
				operation: "model_stream",
				recordedAt: new Date().toISOString(),
			})}
`,
		);

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			catalog: { start: ReturnType<typeof vi.fn>; markInterrupted: ReturnType<typeof vi.fn> };
			workers: Map<string, { descriptor: { lifecycle: string } }>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {});
		internals.catalog = {
			start: vi.fn(async () => {
				throw new Error("catalog startup unavailable");
			}),
			markInterrupted: vi.fn(async () => {}),
		};

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-cat-fail")!;
		const adoptPromise = internals.adoptOrRecoverWorker(worker);
		await vi.advanceTimersByTimeAsync(10_000);
		await adoptPromise;

		expect(existsSync(descriptorPath)).toBe(true);
		expect(existsSync(recoveryJournalPath)).toBe(true);
		expect(internals.workers.has("worker-cat-fail")).toBe(true);
		expect(worker.descriptor.lifecycle).toBe("failed");
	});

	it("retains descriptor and orphan journal when identity-bearing orphan reap fails", async () => {
		const root = createTempDir("prime-pr9-orphan-retain-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "orphan-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-orphan");
		const { descriptorPath, orphanJournalPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-orphan",
			pid: 999_998,
			processStartId: "ps:dead-orphan",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});
		const orphanStartId = sessionLease.getProcessStartId(process.pid);
		expect(orphanStartId).toBeDefined();
		writeFileSync(
			orphanJournalPath,
			`${JSON.stringify({
				version: 1,
				pid: process.pid,
				ownerPid: 999_998,
				processStartId: orphanStartId,
				active: true,
				recordedAt: new Date().toISOString(),
			})}
`,
		);

		vi.spyOn(orphanProcessModule, "killOrphanProcess").mockReturnValue(false);
		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			workers: Map<string, { descriptor: { lifecycle: string } }>;
			handleList(
				client: unknown,
				command: { id: string; type: "list" },
			): Promise<{ success: boolean; data?: { sessions?: SessionSummary[] } }>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {});

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-orphan")!;
		const adoptPromise = internals.adoptOrRecoverWorker(worker);
		await vi.advanceTimersByTimeAsync(0);
		await adoptPromise;

		expect(existsSync(descriptorPath)).toBe(true);
		expect(existsSync(orphanJournalPath)).toBe(true);
		expect(internals.workers.has("worker-orphan")).toBe(true);
		expect(worker.descriptor.lifecycle).toBe("failed");
		const listRes = await internals.handleList({ id: "c1" }, { id: "l1", type: "list" });
		expect(listRes.data?.sessions ?? []).toEqual([]);
	});

	it("fails closed and retains descriptor when orphan journal cannot be read", async () => {
		const root = createTempDir("prime-pr9-orphan-read-err-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "orphan-err-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-orphan-err");
		const { descriptorPath, orphanJournalPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-orphan-err",
			pid: 999_994,
			processStartId: "ps:dead-orphan-err",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});
		writeFileSync(orphanJournalPath, "stub");
		vi.spyOn(orphanProcessModule, "readActiveOrphanProcesses").mockImplementation(() => {
			throw new Error("EACCES: simulated read failure");
		});

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			workers: Map<string, { descriptor: { lifecycle: string } }>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {});

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-orphan-err")!;
		const adoptPromise = internals.adoptOrRecoverWorker(worker);
		await vi.advanceTimersByTimeAsync(0);
		await adoptPromise;

		expect(existsSync(descriptorPath)).toBe(true);
		expect(existsSync(orphanJournalPath)).toBe(true);
		expect(internals.workers.has("worker-orphan-err")).toBe(true);
		expect(worker.descriptor.lifecycle).toBe("failed");
	});

	it("does not delete descriptor when supervisor generation becomes stale after recoverUncertainWorkerOperations", async () => {
		const root = createTempDir("prime-pr9-stale-gen-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "stale-gen-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-stale-gen");
		const { descriptorPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-stale-gen",
			pid: 999_997,
			processStartId: "ps:dead-gen",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		let becameStale = false;
		const staleError = Object.assign(new Error("Supervisor generation is stale"), {
			code: "supervisor_generation_stale",
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			recoverUncertainWorkerOperations(worker: unknown): Promise<void>;
			deleteWorkerDescriptor(worker: unknown): void;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			workers: Map<string, unknown>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {
			if (becameStale) {
				throw staleError;
			}
		});
		vi.spyOn(internals, "recoverUncertainWorkerOperations").mockImplementation(async () => {
			becameStale = true;
		});
		const deleteSpy = vi.spyOn(internals, "deleteWorkerDescriptor");

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-stale-gen")!;
		const adoptPromise = internals.adoptOrRecoverWorker(worker);
		await vi.advanceTimersByTimeAsync(0);
		await adoptPromise;

		expect(deleteSpy).not.toHaveBeenCalled();
		expect(existsSync(descriptorPath)).toBe(true);
		expect(internals.workers.has("worker-stale-gen")).toBe(true);
	});

	it("preserves failed state and descriptor for mid-run worker crashes with live summaries", async () => {
		const root = createTempDir("prime-pr9-midrun-crash-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "midrun-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-midrun");
		const { descriptorPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-midrun",
			pid: 999_996,
			processStartId: "ps:dead-midrun",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			recoverWorker(worker: unknown): Promise<void>;
			deleteWorkerDescriptor(worker: unknown): void;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			workers: Map<string, { descriptor: { lifecycle: string }; summaries: Map<string, SessionSummary> }>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {});
		const deleteSpy = vi.spyOn(internals, "deleteWorkerDescriptor");

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-midrun")!;
		worker.summaries.set("active-worker-midrun", {
			id: "active-worker-midrun",
			lifecycle: "active",
			activity: "idle",
			isSessionActive: true,
			activeSessionId: "active-worker-midrun",
			sessionId: "sess-worker-midrun",
			sessionFile,
			cwd: root,
			isStreaming: false,
			isCompacting: false,
			attachedClients: 0,
			messageCount: 1,
			sessionActions: {
				activeGoal: null,
				activeHeartbeats: [],
				activeCronJobs: [],
				activeRlmChildren: [],
				hasPendingFollowUps: false,
			},
		} as unknown as SessionSummary);

		const recoveryPromise = internals.recoverWorker(worker);
		await vi.advanceTimersByTimeAsync(250);
		await recoveryPromise;

		expect(deleteSpy).not.toHaveBeenCalled();
		expect(existsSync(descriptorPath)).toBe(true);
		expect(internals.workers.has("worker-midrun")).toBe(true);
		expect(worker.descriptor.lifecycle).toBe("failed");
	});

	it.each([
		{ name: "dead pid (gone)", identity: "gone" as const, pid: 999_995 },
		{ name: "recycled pid (replaced)", identity: "replaced" as const, pid: process.pid },
	])("preserves reconnect grace for dead client-owned worker ($name)", async ({ identity, pid }) => {
		const root = createTempDir("prime-pr9-owned-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "owned-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const workerSocketPath = makeSocketPath(root, "worker-owned");
		const { descriptorPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-owned",
			pid,
			processStartId: `stale-owned-${randomUUID()}`,
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
			ownerClientId: "client-owner-1",
		});

		vi.useFakeTimers();
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			adoptOrRecoverWorker(worker: unknown): Promise<void>;
			deleteWorkerDescriptor(worker: unknown): void;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			processIdentity: ReturnType<typeof vi.fn>;
			workers: Map<string, { descriptor: { lifecycle: string; lastError?: string } }>;
		};
		internals.processIdentity = vi.fn(() => identity);
		internals.assertRecoveryAllowed = vi.fn(async () => {});
		const deleteSpy = vi.spyOn(internals, "deleteWorkerDescriptor");

		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-owned")!;
		const adoptPromise = internals.adoptOrRecoverWorker(worker);
		await vi.advanceTimersByTimeAsync(0);
		await adoptPromise;

		expect(deleteSpy).not.toHaveBeenCalled();
		expect(existsSync(descriptorPath)).toBe(true);
		expect(internals.workers.has("worker-owned")).toBe(true);
		expect(worker.descriptor.lifecycle).toBe("failed");
		expect(worker.descriptor.lastError).toBe("Waiting for the owning client to reconnect");
	});

	it("deleteWorkerDescriptor removes only confirmed-dead POSIX sockets and preserves Windows pipes, non-sockets, and live/unknown PIDs", async () => {
		const root = createTempDir("prime-pr9-socket-safety-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const supervisorSocketPath = makeSocketPath(root, "supervisor");

		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			deleteWorkerDescriptor(worker: { descriptorPath: string; descriptor: Record<string, unknown> }): void;
			processIdentity: ReturnType<typeof vi.fn>;
		};

		// 1. Confirmed-dead ("gone" and "replaced") POSIX socket -> unlinked
		for (const identity of ["gone", "replaced"] as const) {
			internals.processIdentity = vi.fn(() => identity);
			const sockPath = makeSocketPath(root, `dead-${identity}`);
			const hadSocket = await bindUnixSocketIfPosix(sockPath);
			const descriptorPath = join(descriptorDir, `dead-${identity}.json`);
			const recoveryPath = join(descriptorDir, `dead-${identity}.recovery.jsonl`);
			writeFileSync(descriptorPath, "{}");
			writeFileSync(recoveryPath, "");
			expect(existsSync(sockPath)).toBe(hadSocket);
			internals.deleteWorkerDescriptor({
				descriptorPath,
				descriptor: {
					workerId: `dead-${identity}`,
					pid: 999_990,
					processStartId: "ps:old",
					socketPath: sockPath,
					recoveryJournalPath: recoveryPath,
				},
			});
			expect(existsSync(descriptorPath)).toBe(false);
			expect(existsSync(recoveryPath)).toBe(false);
			expect(existsSync(sockPath)).toBe(false);
		}

		// 2. Live ("current") or unverifiable ("unknown") PID -> POSIX socket MUST NOT be unlinked
		for (const identity of ["current", "unknown"] as const) {
			internals.processIdentity = vi.fn(() => identity);
			const sockPath = makeSocketPath(root, `live-${identity}`);
			const hadSocket = await bindUnixSocketIfPosix(sockPath);
			const descriptorPath = join(descriptorDir, `live-${identity}.json`);
			const recoveryPath = join(descriptorDir, `live-${identity}.recovery.jsonl`);
			writeFileSync(descriptorPath, "{}");
			writeFileSync(recoveryPath, "");
			internals.deleteWorkerDescriptor({
				descriptorPath,
				descriptor: {
					workerId: `live-${identity}`,
					pid: process.pid,
					processStartId: "ps:live",
					socketPath: sockPath,
					recoveryJournalPath: recoveryPath,
				},
			});
			expect(existsSync(sockPath)).toBe(hadSocket);
		}

		// 3. Regular file and directory at socketPath -> MUST NOT be unlinked even when PID is dead
		internals.processIdentity = vi.fn(() => "gone");
		const regularFilePath = join(root, "not-a-socket.txt");
		writeFileSync(regularFilePath, "keep-me");
		const dirPath = join(root, "not-a-socket-dir");
		mkdirSync(dirPath);
		for (const nonSocketPath of [regularFilePath, dirPath]) {
			const descriptorPath = join(descriptorDir, `nonsock-${randomUUID().slice(0, 6)}.json`);
			const recoveryPath = join(descriptorDir, `nonsock-${randomUUID().slice(0, 6)}.recovery.jsonl`);
			writeFileSync(descriptorPath, "{}");
			writeFileSync(recoveryPath, "");
			internals.deleteWorkerDescriptor({
				descriptorPath,
				descriptor: {
					workerId: "nonsock",
					pid: 999_991,
					processStartId: "ps:old",
					socketPath: nonSocketPath,
					recoveryJournalPath: recoveryPath,
				},
			});
			expect(existsSync(nonSocketPath)).toBe(true);
		}

		// 4. Windows named pipe path -> short-circuits before processIdentity or lstatSync
		const pipeSocketPath = "\\\\.\\pipe\\prime-agent-test-pipe";
		expect(isWindowsNamedPipePath(pipeSocketPath)).toBe(true);
		const pipeIdentitySpy = vi.fn(() => "gone");
		internals.processIdentity = pipeIdentitySpy;
		const pipeDescriptorPath = join(descriptorDir, "win-pipe.json");
		const pipeRecoveryPath = join(descriptorDir, "win-pipe.recovery.jsonl");
		writeFileSync(pipeDescriptorPath, "{}");
		writeFileSync(pipeRecoveryPath, "");
		internals.deleteWorkerDescriptor({
			descriptorPath: pipeDescriptorPath,
			descriptor: {
				workerId: "win-pipe",
				pid: 999_992,
				processStartId: "win:old",
				socketPath: pipeSocketPath,
				recoveryJournalPath: pipeRecoveryPath,
			},
		});
		expect(pipeIdentitySpy).not.toHaveBeenCalled();
		expect(existsSync(pipeDescriptorPath)).toBe(false);
	});

	it("AgentDaemon shutdown keeps exit/SIGTERM cleanup active during closeSession, cleans socket on re-entrant SIGTERM, and bounds half-open clients", async () => {
		vi.useFakeTimers();

		const makeDaemon = () => {
			const root = createTempDir("prime-pr9-daemon-shutdown-");
			const socketPath = makeSocketPath(root, "worker-mode");
			const daemon = new AgentDaemon(socketPath, {
				defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
				createRuntime: vi.fn() as never,
			});
			const internals = daemon as unknown as {
				registerSignalHandlers(): void;
				shutdown(exitCode: number): Promise<never>;
				closeSession(state: unknown, reason: string): Promise<void>;
				cleanupSocketPath(): void;
				signalCleanupHandlers: Array<() => void>;
				sessions: Map<string, unknown>;
				clients: Set<{
					detachInput: ReturnType<typeof vi.fn>;
					socket: {
						end: ReturnType<typeof vi.fn>;
						destroy: ReturnType<typeof vi.fn>;
						write: ReturnType<typeof vi.fn>;
						writableNeedDrain?: boolean;
					};
				}>;
				server: { close: ReturnType<typeof vi.fn> };
				summarizer: { stop: ReturnType<typeof vi.fn> };
				cronScheduler: { stop: ReturnType<typeof vi.fn> };
				log: ReturnType<typeof vi.fn>;
				ownsSocketPath: boolean;
			};
			internals.summarizer = { stop: vi.fn() };
			internals.cronScheduler = { stop: vi.fn() };
			internals.log = vi.fn();
			internals.ownsSocketPath = true;
			return { daemon, internals };
		};

		// Part A: exit & SIGTERM handlers stay registered during closeSession(), and re-entrant SIGTERM cleans socket before process.exit
		{
			const { internals } = makeDaemon();
			const baseExitCount = process.listenerCount("exit");
			const baseSigtermCount = process.listenerCount("SIGTERM");
			internals.registerSignalHandlers();
			expect(process.listenerCount("exit")).toBe(baseExitCount + 1);
			expect(process.listenerCount("SIGTERM")).toBe(baseSigtermCount + 1);

			const closeStarted = createDeferred<void>();
			const allowCloseFinish = createDeferred<void>();
			internals.sessions.set("s1", { id: "s1" });
			internals.closeSession = vi.fn(async () => {
				closeStarted.resolve();
				await allowCloseFinish.promise;
			});
			internals.server = {
				close: vi.fn((cb?: () => void) => cb?.()),
			};
			const cleanupSpy = vi.spyOn(internals, "cleanupSocketPath");
			const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => {
				throw new Error("MOCK_PROCESS_EXIT");
			}) as never);

			const firstShutdown = internals.shutdown(143).catch((err) => err);
			await closeStarted.promise;

			// Handlers MUST still be registered while closeSession() is awaiting!
			expect(process.listenerCount("exit")).toBe(baseExitCount + 1);
			expect(process.listenerCount("SIGTERM")).toBe(baseSigtermCount + 1);

			// Re-entrant SIGTERM during closeSession() MUST invoke cleanupSocketPath() before process.exit(143)!
			await expect(internals.shutdown(143)).rejects.toThrow("MOCK_PROCESS_EXIT");
			expect(cleanupSpy).toHaveBeenCalledTimes(1);
			expect(internals.ownsSocketPath).toBe(false);
			expect(exitSpy).toHaveBeenCalledWith(143);

			// Finish first shutdown cleanly and verify no leaked listeners remain
			allowCloseFinish.resolve();
			await firstShutdown;
			expect(process.listenerCount("exit")).toBe(baseExitCount);
			expect(process.listenerCount("SIGTERM")).toBe(baseSigtermCount);
		}

		// Part B: Half-open client socket whose peer never closes does not hang server.close() forever
		{
			const { internals } = makeDaemon();
			const baseExitCount = process.listenerCount("exit");
			const baseSigtermCount = process.listenerCount("SIGTERM");
			internals.registerSignalHandlers();
			const client = {
				detachInput: vi.fn(),
				socket: {
					end: vi.fn(),
					destroy: vi.fn(),
					write: vi.fn(() => true),
				},
			};
			internals.clients.add(client);
			// server.close intentionally never invokes its callback (simulating stuck half-open socket)
			internals.server = {
				close: vi.fn(),
			};
			const cleanupSpy = vi.spyOn(internals, "cleanupSocketPath");
			const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => {
				throw new Error("MOCK_PROCESS_EXIT");
			}) as never);

			const shutdownPromise = internals.shutdown(143).catch((err) => err);
			await vi.advanceTimersByTimeAsync(0);
			expect(client.socket.end).toHaveBeenCalledOnce();
			expect(client.socket.destroy).not.toHaveBeenCalled();

			// Advance past bounded grace timer -> remaining half-open socket is destroyed and cleanupSocketPath runs!
			await vi.advanceTimersByTimeAsync(300);
			const result = await shutdownPromise;
			expect(result).toBeInstanceOf(Error);
			expect((result as Error).message).toBe("MOCK_PROCESS_EXIT");
			expect(client.socket.destroy).toHaveBeenCalledOnce();
			expect(cleanupSpy).toHaveBeenCalledTimes(1);
			expect(exitSpy).toHaveBeenCalledWith(143);
			expect(process.listenerCount("exit")).toBe(baseExitCount);
			expect(process.listenerCount("SIGTERM")).toBe(baseSigtermCount);
		}
	});
});
