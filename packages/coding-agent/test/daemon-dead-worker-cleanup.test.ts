import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer, type Server } from "node:net";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { probeDaemonVersion } from "../src/cli/daemon-launch.js";
import * as orphanProcessModule from "../src/core/orphan-process-journal.js";
import * as sessionLease from "../src/core/session-lease.js";
import { AgentDaemon } from "../src/modes/daemon/daemon-mode.js";
import type { SessionSummary } from "../src/modes/daemon/daemon-session-list.js";
import { isWindowsNamedPipePath } from "../src/modes/daemon/daemon-socket.js";
import {
	DaemonSupervisor,
	resolveSafeStalePosixWorkerSocketPath,
	WORKER_ADOPTION_PROBE_TIMEOUT_MS,
	workerSocketPath,
} from "../src/modes/daemon/daemon-supervisor.js";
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

function isolatePosixSocketDir(): void {
	if (process.platform !== "win32") {
		const shortTmp = mkdtempSync(join("/tmp", "pa9-"));
		tempPaths.push(shortTmp);
		vi.stubEnv("TMPDIR", shortTmp);
	}
}

async function bindUnixSocketIfPosix(socketPath: string): Promise<boolean> {
	if (isWindowsNamedPipePath(socketPath)) {
		return false;
	}
	mkdirSync(dirname(socketPath), { recursive: true, mode: 0o700 });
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
		isolatePosixSocketDir();
		const root = createTempDir("prime-pr9-dead-startup-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "dead-session.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const deadWorkerSocketPath = workerSocketPath(supervisorSocketPath, "worker-dead");
		const hadSocketFile = await bindUnixSocketIfPosix(deadWorkerSocketPath);

		const { descriptorPath, recoveryJournalPath, orphanJournalPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-dead",
			pid: 999_999,
			processStartId: "ps:old-dead",
			socketPath: deadWorkerSocketPath,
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
		expect(existsSync(deadWorkerSocketPath)).toBe(hadSocketFile);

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
		expect(existsSync(deadWorkerSocketPath)).toBe(false);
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
		const { descriptorPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-orphan-err",
			pid: 999_994,
			processStartId: "ps:dead-orphan-err",
			socketPath: workerSocketPath,
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
		});
		// Intentionally do not write a stub file so existsSync() would be false (like on EACCES on parent dir):
		// hasRetainedOrphanProcessJournal must rely on readActiveOrphanProcesses() and fail closed on non-ENOENT errors.
		vi.spyOn(orphanProcessModule, "readActiveOrphanProcesses").mockImplementation(() => {
			throw Object.assign(new Error("EACCES: simulated read failure"), { code: "EACCES" });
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
		const rosterEntry = (
			supervisor as unknown as {
				workerRosterEntries(w: unknown): Array<{ statusLabel?: string; summary: { workerState?: string } }>;
			}
		).workerRosterEntries(worker)[0];
		expect(rosterEntry?.summary.workerState).toBe("failed");
		expect(rosterEntry?.statusLabel).toBe("failed");
	});

	it("deleteWorkerDescriptor removes only confirmed-dead canonical POSIX sockets and preserves Windows pipes, non-sockets, outside/active sockets, invalid PIDs, and live/unknown PIDs", async () => {
		isolatePosixSocketDir();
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
			workers: Map<string, { descriptor: Record<string, unknown> }>;
		};

		// 1. Confirmed-dead ("gone" and "replaced") canonical POSIX worker socket -> unlinked
		for (const identity of ["gone", "replaced"] as const) {
			internals.processIdentity = vi.fn(() => identity);
			const workerId = `dead-${identity}`;
			const sockPath = workerSocketPath(supervisorSocketPath, workerId);
			const hadSocket = await bindUnixSocketIfPosix(sockPath);
			const descriptorPath = join(descriptorDir, `${workerId}.json`);
			const recoveryPath = join(descriptorDir, `${workerId}.recovery.jsonl`);
			writeFileSync(descriptorPath, "{}");
			writeFileSync(recoveryPath, "");
			expect(existsSync(sockPath)).toBe(hadSocket);
			internals.deleteWorkerDescriptor({
				descriptorPath,
				descriptor: {
					workerId,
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
			const workerId = `live-${identity}`;
			const sockPath = workerSocketPath(supervisorSocketPath, workerId);
			const hadSocket = await bindUnixSocketIfPosix(sockPath);
			const descriptorPath = join(descriptorDir, `${workerId}.json`);
			const recoveryPath = join(descriptorDir, `${workerId}.recovery.jsonl`);
			writeFileSync(descriptorPath, "{}");
			writeFileSync(recoveryPath, "");
			internals.deleteWorkerDescriptor({
				descriptorPath,
				descriptor: {
					workerId,
					pid: process.pid,
					processStartId: "ps:live",
					socketPath: sockPath,
					recoveryJournalPath: recoveryPath,
				},
			});
			expect(existsSync(sockPath)).toBe(hadSocket);
		}

		// 3. Regular file, directory, symlink-to-socket, outside socket, and active sibling socket -> MUST NOT be unlinked
		internals.processIdentity = vi.fn(() => "gone");
		if (process.platform !== "win32") {
			const fileWorkerId = "nonsock-file";
			const fileAtCanonical = workerSocketPath(supervisorSocketPath, fileWorkerId);
			mkdirSync(dirname(fileAtCanonical), { recursive: true, mode: 0o700 });
			writeFileSync(fileAtCanonical, "keep-me");
			internals.deleteWorkerDescriptor({
				descriptorPath: join(descriptorDir, "nonsock-file.json"),
				descriptor: {
					workerId: fileWorkerId,
					pid: 999_991,
					processStartId: "ps:old",
					socketPath: fileAtCanonical,
					recoveryJournalPath: join(descriptorDir, "nonsock-file.recovery.jsonl"),
				},
			});
			expect(existsSync(fileAtCanonical)).toBe(true);

			const dirWorkerId = "nonsock-dir";
			const dirAtCanonical = workerSocketPath(supervisorSocketPath, dirWorkerId);
			mkdirSync(dirAtCanonical, { recursive: true });
			internals.deleteWorkerDescriptor({
				descriptorPath: join(descriptorDir, "nonsock-dir.json"),
				descriptor: {
					workerId: dirWorkerId,
					pid: 999_991,
					processStartId: "ps:old",
					socketPath: dirAtCanonical,
					recoveryJournalPath: join(descriptorDir, "nonsock-dir.recovery.jsonl"),
				},
			});
			expect(existsSync(dirAtCanonical)).toBe(true);

			// Outside POSIX socket and symlink-to-socket MUST NOT be unlinked
			const outsideSocket = makeSocketPath(root, "outside");
			expect(await bindUnixSocketIfPosix(outsideSocket)).toBe(true);
			internals.deleteWorkerDescriptor({
				descriptorPath: join(descriptorDir, "outside.json"),
				descriptor: {
					workerId: "outside",
					pid: 999_991,
					processStartId: "ps:old",
					socketPath: outsideSocket,
					recoveryJournalPath: join(descriptorDir, "outside.recovery.jsonl"),
				},
			});
			expect(existsSync(outsideSocket)).toBe(true);

			const symWorkerId = "sym-worker";
			const symAtCanonical = workerSocketPath(supervisorSocketPath, symWorkerId);
			symlinkSync(outsideSocket, symAtCanonical);
			internals.deleteWorkerDescriptor({
				descriptorPath: join(descriptorDir, "sym-worker.json"),
				descriptor: {
					workerId: symWorkerId,
					pid: 999_991,
					processStartId: "ps:old",
					socketPath: symAtCanonical,
					recoveryJournalPath: join(descriptorDir, "sym-worker.recovery.jsonl"),
				},
			});
			expect(existsSync(symAtCanonical)).toBe(true);
			expect(existsSync(outsideSocket)).toBe(true);

			// Active sibling worker socket MUST NOT be unlinked
			const sharedSock = workerSocketPath(supervisorSocketPath, "shared-dead");
			expect(await bindUnixSocketIfPosix(sharedSock)).toBe(true);
			internals.workers.set("active-sibling", {
				descriptor: { workerId: "active-sibling", socketPath: sharedSock },
			});
			internals.deleteWorkerDescriptor({
				descriptorPath: join(descriptorDir, "shared-dead.json"),
				descriptor: {
					workerId: "shared-dead",
					pid: 999_991,
					processStartId: "ps:old",
					socketPath: sharedSock,
					recoveryJournalPath: join(descriptorDir, "shared-dead.recovery.jsonl"),
				},
			});
			expect(existsSync(sharedSock)).toBe(true);
			internals.workers.delete("active-sibling");
		}

		// 4. Windows named pipe paths and invalid PIDs -> short-circuit before processIdentity or lstatSync
		for (const pipeSocketPath of ["\\\\.\\pipe\\prime-agent-test-pipe", "\\\\?\\pipe\\prime-agent-test-pipe-2"]) {
			expect(isWindowsNamedPipePath(pipeSocketPath)).toBe(true);
			const pipeIdentitySpy = vi.fn(() => "gone");
			internals.processIdentity = pipeIdentitySpy;
			const pipeDescriptorPath = join(descriptorDir, `win-pipe-${randomUUID().slice(0, 6)}.json`);
			const pipeRecoveryPath = join(descriptorDir, `win-pipe-${randomUUID().slice(0, 6)}.recovery.jsonl`);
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
		}
		for (const badPid of [0, -1, Number.NaN]) {
			const badPidIdentitySpy = vi.fn(() => "gone");
			internals.processIdentity = badPidIdentitySpy;
			const descPath = join(descriptorDir, `bad-pid-${randomUUID().slice(0, 6)}.json`);
			writeFileSync(descPath, "{}");
			internals.deleteWorkerDescriptor({
				descriptorPath: descPath,
				descriptor: {
					workerId: "bad-pid",
					pid: badPid,
					socketPath: workerSocketPath(supervisorSocketPath, "bad-pid"),
					recoveryJournalPath: join(descriptorDir, "bad-pid.recovery.jsonl"),
				},
			});
			expect(badPidIdentitySpy).not.toHaveBeenCalled();
			expect(existsSync(descPath)).toBe(false);
		}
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

		// Part C: Throwing closeSession does not skip remaining sessions, server close, socket cleanup, or process.exit
		{
			const { internals } = makeDaemon();
			const baseExitCount = process.listenerCount("exit");
			const baseSigtermCount = process.listenerCount("SIGTERM");
			internals.registerSignalHandlers();
			internals.sessions.set("s1", { activeSessionId: "s1" });
			internals.sessions.set("s2", { activeSessionId: "s2" });
			const closedIds: string[] = [];
			internals.closeSession = vi.fn(async (state: { activeSessionId?: string }) => {
				closedIds.push(state.activeSessionId ?? "unknown");
				if (state.activeSessionId === "s1") {
					throw new Error("simulated closeSession failure");
				}
			});
			internals.server = {
				close: vi.fn((cb?: () => void) => cb?.()),
			};
			const cleanupSpy = vi.spyOn(internals, "cleanupSocketPath");
			const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => {
				throw new Error("MOCK_PROCESS_EXIT");
			}) as never);

			await expect(internals.shutdown(143)).rejects.toThrow("MOCK_PROCESS_EXIT");
			expect(closedIds).toEqual(["s1", "s2"]);
			expect(internals.server.close).toHaveBeenCalledOnce();
			expect(cleanupSpy).toHaveBeenCalledTimes(1);
			expect(exitSpy).toHaveBeenCalledWith(143);
			expect(process.listenerCount("exit")).toBe(baseExitCount);
			expect(process.listenerCount("SIGTERM")).toBe(baseSigtermCount);
		}
	});

	it("resolveSafeStalePosixWorkerSocketPath enforces worker socket directory, canonical filename, active/supervisor guards, and traversal safety", () => {
		const root = createTempDir("prime-pr9-sock-validate-");
		const workerSocketDir = join(root, "sock-dir");
		const outsideDir = join(root, "outside-dir");
		mkdirSync(workerSocketDir, { recursive: true });
		mkdirSync(outsideDir, { recursive: true });
		const supervisorSocketPath = join(root, "supervisor.sock");
		const workerId = "dead-worker-123456";
		// Compute canonical worker basename via workerSocketPath on POSIX or hashing the same supervisor path.
		const expectedBaseName = (() => {
			const fromHelper = workerSocketPath(supervisorSocketPath, workerId);
			if (!isWindowsNamedPipePath(fromHelper)) {
				return basename(fromHelper);
			}
			// Win32 pipe name is \\.\pipe\prime-agent-worker-<key>-<id12>
			const suffix = fromHelper.slice("\\\\.\\pipe\\prime-agent-".length);
			return `${suffix}.sock`;
		})();
		const canonicalPath = join(workerSocketDir, expectedBaseName);
		const expectedCanonical = join(realpathSync(workerSocketDir), expectedBaseName);

		// Valid canonical path inside workerSocketDir on POSIX -> accepted
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: canonicalPath,
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBe(expectedCanonical);

		// win32 platform always returns undefined
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: canonicalPath,
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				platform: "win32",
			}),
		).toBeUndefined();

		// Windows named pipes rejected even when platform is POSIX
		for (const pipePath of ["\\\\.\\pipe\\prime-agent-worker-abc", "\\\\?\\pipe\\prime-agent-worker-abc"]) {
			expect(
				resolveSafeStalePosixWorkerSocketPath({
					socketPath: pipePath,
					workerId,
					supervisorSocketPath,
					workerSocketDir,
					platform: "linux",
				}),
			).toBeUndefined();
		}

		// Rejects supervisor own socket, active sibling socket, outside dir, wrong basename, relative path, .. traversal, trailing slash, crafted workerId
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: canonicalPath,
				workerId,
				supervisorSocketPath: canonicalPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBeUndefined();
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: canonicalPath,
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				activeWorkerSocketPaths: [canonicalPath],
				platform: "linux",
			}),
		).toBeUndefined();
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: join(outsideDir, expectedBaseName),
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBeUndefined();
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: join(workerSocketDir, "unrelated.sock"),
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBeUndefined();
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: expectedBaseName,
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBeUndefined();
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: `${workerSocketDir}/../sock-dir/${expectedBaseName}`,
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBeUndefined();
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: `${canonicalPath}/`,
				workerId,
				supervisorSocketPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBeUndefined();
		expect(
			resolveSafeStalePosixWorkerSocketPath({
				socketPath: canonicalPath,
				workerId: "../escape",
				supervisorSocketPath,
				workerSocketDir,
				platform: "linux",
			}),
		).toBeUndefined();

		// Rejects symlinked worker socket dir or symlinked parent dir (when symlinks are permitted)
		const symlinkedDir = join(root, "symlink-sock-dir");
		let createdDirSymlink = false;
		try {
			symlinkSync(outsideDir, symlinkedDir, process.platform === "win32" ? "junction" : "dir");
			createdDirSymlink = true;
		} catch {
			createdDirSymlink = false;
		}
		if (createdDirSymlink) {
			expect(
				resolveSafeStalePosixWorkerSocketPath({
					socketPath: join(symlinkedDir, expectedBaseName),
					workerId,
					supervisorSocketPath,
					workerSocketDir: symlinkedDir,
					platform: "linux",
				}),
			).toBeUndefined();
		}
	});

	it("retireDeadWorker clears ownerCleanupTimer, closes lingering client/pendingClient, disposes transcript caches, and ignores concurrent double-retirement", async () => {
		vi.useFakeTimers();
		const root = createTempDir("prime-pr9-retire-cleanup-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "retire-cleanup.jsonl");
		writeFileSync(sessionFile, "");
		const supervisorSocketPath = makeSocketPath(root, "supervisor");
		const { descriptorPath } = writeDeadDescriptor({
			descriptorDir,
			workerId: "worker-cleanup",
			pid: 999_989,
			processStartId: "ps:dead-cleanup",
			socketPath: workerSocketPath(supervisorSocketPath, "worker-cleanup"),
			supervisorSocketPath,
			sessionFile,
			sessionDir: root,
			ownerClientId: "owner-cleanup-1",
		});
		const supervisor = new DaemonSupervisor(supervisorSocketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			scheduleOwnedWorkerCleanup(worker: unknown): void;
			stopWorker: ReturnType<typeof vi.fn>;
			retireDeadWorker(worker: unknown, options?: { notifyHeartbeats?: boolean }): void;
			deleteWorkerDescriptor(worker: unknown): void;
			processIdentity: ReturnType<typeof vi.fn>;
			workers: Map<
				string,
				{
					ownerCleanupTimer?: ReturnType<typeof setTimeout>;
					client?: { close: ReturnType<typeof vi.fn> };
					pendingClient?: { close: ReturnType<typeof vi.fn> };
					transcriptCaches: Map<
						string,
						{ complete: boolean; markFailed: ReturnType<typeof vi.fn>; dispose: ReturnType<typeof vi.fn> }
					>;
					snapshotCache: Map<string, unknown>;
					snapshotLoads: Map<string, unknown>;
				}
			>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		const stopSpy = vi.spyOn(internals, "stopWorker").mockResolvedValue(undefined);
		const deleteSpy = vi.spyOn(internals, "deleteWorkerDescriptor");
		internals.loadWorkerDescriptors();
		const worker = internals.workers.get("worker-cleanup")!;
		internals.scheduleOwnedWorkerCleanup(worker);
		expect(worker.ownerCleanupTimer).toBeDefined();
		const clientClose = vi.fn();
		const pendingClose = vi.fn();
		worker.client = { close: clientClose };
		worker.pendingClient = { close: pendingClose };
		const transcript = { complete: false, markFailed: vi.fn(), dispose: vi.fn() };
		worker.transcriptCaches.set("active-worker-cleanup", transcript);
		worker.snapshotCache.set("active-worker-cleanup", { cached: true });
		worker.snapshotLoads.set("active-worker-cleanup:full", Promise.resolve());

		internals.retireDeadWorker(worker);
		// Second call must be a no-op once worker has left this.workers.
		internals.retireDeadWorker(worker);

		expect(worker.ownerCleanupTimer).toBeUndefined();
		await vi.advanceTimersByTimeAsync(120_000);
		expect(vi.getTimerCount()).toBe(0);
		expect(stopSpy).not.toHaveBeenCalled();
		expect(clientClose).toHaveBeenCalledOnce();
		expect(pendingClose).toHaveBeenCalledOnce();
		expect(worker.client).toBeUndefined();
		expect(worker.pendingClient).toBeUndefined();
		expect(transcript.markFailed).toHaveBeenCalledOnce();
		expect(transcript.dispose).toHaveBeenCalledOnce();
		expect(worker.transcriptCaches.size).toBe(0);
		expect(worker.snapshotCache.size).toBe(0);
		expect(worker.snapshotLoads.size).toBe(0);
		expect(deleteSpy).toHaveBeenCalledOnce();
		expect(existsSync(descriptorPath)).toBe(false);
	});
});
