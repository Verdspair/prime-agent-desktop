import { randomUUID } from "node:crypto";
import { EventEmitter } from "node:events";
import { existsSync, mkdirSync, mkdtempSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createServer, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ReplKernelManager } from "../src/core/kernel/repl-manager.js";
import { clearWindowsProcessStartIdCache, getWindowsProcessStartId } from "../src/core/session-lease.js";
import type { ActiveSessionState, DaemonSocketClient } from "../src/modes/daemon/active-session-state.js";
import { CommandRecoveryJournal } from "../src/modes/daemon/command-recovery-journal.js";
import { DaemonClient } from "../src/modes/daemon/daemon-client.js";
import { DaemonSessionRecoveringError } from "../src/modes/daemon/daemon-errors.js";
import { AgentDaemon } from "../src/modes/daemon/daemon-mode.js";
import {
	DAEMON_PROTOCOL_INFO,
	type DaemonPeerTransportTicket,
	type DaemonResponse,
	isDaemonMutatingCommand,
} from "../src/modes/daemon/daemon-protocol.js";
import { createDaemonSessionTransport, DaemonRoutedClient } from "../src/modes/daemon/daemon-routed-client.js";
import type { SessionSummary } from "../src/modes/daemon/daemon-session-list.js";
import {
	defaultDaemonSocketDir,
	isWindowsNamedPipePath,
	supervisorLaunchLockDir,
} from "../src/modes/daemon/daemon-socket.js";
import {
	DaemonSupervisor,
	SUPERVISOR_STARTUP_ADOPTION_BUDGET_MS,
	WORKER_ADOPTION_PROBE_TIMEOUT_MS,
	WORKER_CONTROL_REQUEST_TIMEOUT_MS,
	WORKER_RECOVERY_PROBE_TIMEOUT_MS,
	workerRequestTimeoutMs,
} from "../src/modes/daemon/daemon-supervisor.js";
import { DaemonWorkerProbeTimeoutError } from "../src/modes/daemon/daemon-worker-client.js";
import { type DaemonWorkerFrameHeader, isDaemonWorkerFrameHeader } from "../src/modes/daemon/daemon-worker-protocol.js";
import {
	DEFAULT_PRIVATE_FRAME_LIMITS,
	encodePrivateFrame,
	type PrivateFrame,
	PrivateFramedChannel,
} from "../src/modes/session-worker/private-framing.js";
import { tryAcquireDirLock } from "../src/utils/dir-lock.js";

const originalPlatform = Object.getOwnPropertyDescriptor(process, "platform")!;
const tempPaths: string[] = [];

function createTempDir(prefix: string): string {
	const dir = mkdtempSync(join(tmpdir(), prefix));
	tempPaths.push(dir);
	return dir;
}

afterEach(() => {
	vi.restoreAllMocks();
	vi.useRealTimers();
	vi.unstubAllEnvs();
	clearWindowsProcessStartIdCache();
	Object.defineProperty(process, "platform", originalPlatform);
	for (const path of tempPaths.splice(0)) {
		rmSync(path, { recursive: true, force: true });
	}
});

describe("1. Windows named-pipe replacement supervisor lock path", () => {
	it("detects Windows named pipe paths accurately", () => {
		expect(isWindowsNamedPipePath("\\\\.\\pipe\\prime-agent-daemon")).toBe(true);
		expect(isWindowsNamedPipePath("\\\\?\\pipe\\prime-agent-worker-abc123")).toBe(true);
		expect(isWindowsNamedPipePath("/tmp/prime-agent/daemon.sock")).toBe(false);
		expect(isWindowsNamedPipePath("\\\\.\\pipe\\")).toBe(false);
		expect(isWindowsNamedPipePath("\\\\.\\pipe\\..")).toBe(false);
	});

	it("places supervisor launch lock inside a real directory instead of \\\\.\\pipe\\", async () => {
		const pipePath = "\\\\.\\pipe\\prime-agent-daemon-test";
		const key = `t${randomUUID().replace(/-/g, "").slice(0, 10)}`;
		const lockDir = supervisorLaunchLockDir(pipePath, key);
		tempPaths.push(lockDir);

		expect(lockDir.toLowerCase()).not.toContain("\\\\.\\pipe\\");
		expect(lockDir.startsWith(defaultDaemonSocketDir())).toBe(true);
		expect(existsSync(defaultDaemonSocketDir())).toBe(true);

		const result = await tryAcquireDirLock(lockDir, () => false);
		expect(result).toBe("acquired");
	});
});

describe("2. Windows direct peer transport ticket issuance and workerInstanceId handshake", () => {
	function makeIssuingSupervisor(requestWorker: ReturnType<typeof vi.fn>, summary: SessionSummary) {
		return Object.assign(Object.create(DaemonSupervisor.prototype), {
			generation: "gen-win-1",
			assertCurrentOwnership: vi.fn(async () => undefined),
			refreshWorkerSummaries: vi.fn(async () => undefined),
			requireAvailableWorkerClient: vi.fn(() => ({ requestWorker })),
			findSummaryInWorker: vi.fn(() => summary),
			processIdentity: vi.fn(() => "current"),
		}) as {
			issuePeerTransport(worker: unknown, summary: SessionSummary): Promise<DaemonPeerTransportTicket>;
		};
	}

	it("issues a ticket on win32 for a valid named pipe without requiring dev/ino socketIdentity", async () => {
		Object.defineProperty(process, "platform", { value: "win32" });
		const pipePath = `\\\\.\\pipe\\prime-agent-worker-test-${randomUUID().slice(0, 8)}`;
		const summary = { id: "active-win-1", activeSessionId: "active-win-1" } as unknown as SessionSummary;
		const requestWorker = vi.fn(async () => ({
			type: "response",
			command: "worker_register_peer_transport",
			success: true,
		}));
		const supervisor = makeIssuingSupervisor(requestWorker, summary);
		const worker = {
			peerTransportCapable: true,
			descriptor: {
				workerId: "worker-win-1",
				workerInstanceId: "win-instance-1",
				pid: process.pid,
				processStartId: "win:12345",
				socketPath: pipePath,
				rootActiveSessionId: "active-win-1",
			},
		};

		const ticket = await supervisor.issuePeerTransport(worker, summary);
		expect(ticket).toMatchObject({
			purpose: "session_client",
			socketPath: pipePath,
			workerInstanceId: "win-instance-1",
			activeSessionId: "active-win-1",
		});
		expect(ticket.socketIdentity).toBeUndefined();
		expect(requestWorker).toHaveBeenCalledOnce();
	});

	it("rejects non-pipe socket paths on win32 during ticket issuance", async () => {
		Object.defineProperty(process, "platform", { value: "win32" });
		const summary = { id: "active-win-2", activeSessionId: "active-win-2" } as unknown as SessionSummary;
		const requestWorker = vi.fn();
		const supervisor = makeIssuingSupervisor(requestWorker, summary);
		const worker = {
			peerTransportCapable: true,
			descriptor: {
				workerId: "worker-win-2",
				workerInstanceId: "win-instance-2",
				pid: process.pid,
				processStartId: "win:12345",
				socketPath: "C:\\temp\\not-a-pipe.sock",
				rootActiveSessionId: "active-win-2",
			},
		};

		await expect(supervisor.issuePeerTransport(worker, summary)).rejects.toThrow("valid Windows named pipe");
		expect(requestWorker).not.toHaveBeenCalled();
	});

	it("completes end-to-end Windows named-pipe peer handshake and rejects hijacked workerInstanceId", async () => {
		// test-policy: allow environment-gated-path -- exercises live Win32 named pipe server and client peer handshake
		if (process.platform !== "win32") return;

		const pipePath = `\\\\.\\pipe\\prime-agent-test-peer-${randomUUID().slice(0, 12)}`;
		const expectedInstanceId = `worker-inst-${randomUUID().slice(0, 8)}`;
		const grantId = randomUUID();
		const token = "secret-peer-token-123";
		let receivedPeerAuthOnServer = false;

		const startMockWorkerPipe = async (announcedInstanceId: string | undefined) => {
			receivedPeerAuthOnServer = false;
			const server = createServer((socket) => {
				const channel = new PrivateFramedChannel(socket, isDaemonWorkerFrameHeader);
				channel.onFrame((frame) => {
					if (frame.header.kind !== "command") return;
					const parsed = JSON.parse(frame.payload.toString("utf8")) as {
						id?: string;
						type?: string;
						token?: string;
						workerInstanceId?: string;
					};
					if (parsed.type === "peer_auth") {
						receivedPeerAuthOnServer = true;
						const ok = parsed.token === token && parsed.workerInstanceId === expectedInstanceId;
						void channel.send(
							{ kind: "outbound", outboundType: "response", requestId: parsed.id },
							Buffer.from(
								`${JSON.stringify({
									id: parsed.id,
									type: "response",
									command: "peer_auth",
									success: ok,
									...(ok
										? {
												data: {
													workerInstanceId: expectedInstanceId,
													activeSessionId: "active-1",
													purpose: "session_client",
												},
											}
										: { error: "Peer authentication failed" }),
								})}\n`,
							),
						);
					}
				});
				void channel.send(
					{ kind: "outbound", outboundType: "daemon_hello" },
					Buffer.from(
						`${JSON.stringify({
							type: "daemon_hello",
							socketPath: pipePath,
							protocol: DAEMON_PROTOCOL_INFO,
							...(announcedInstanceId !== undefined ? { workerInstanceId: announcedInstanceId } : {}),
							clientId: "peer-1",
							serverCapabilities: ["user_python_exec"],
						})}\n`,
					),
				);
			});
			await new Promise<void>((resolve, reject) => {
				server.once("error", reject);
				server.listen(pipePath, () => {
					server.off("error", reject);
					resolve();
				});
			});
			return server;
		};

		const makeSupervisor = () => {
			const ticket: DaemonPeerTransportTicket = {
				purpose: "session_client",
				socketPath: pipePath,
				workerInstanceId: expectedInstanceId,
				activeSessionId: "active-1",
				grantId,
				token,
				expiresAt: new Date(Date.now() + 10_000).toISOString(),
			};
			return {
				hello: {
					type: "daemon_hello" as const,
					socketPath: "\\\\.\\pipe\\supervisor",
					protocol: DAEMON_PROTOCOL_INFO,
					clientId: "sup-client",
					serverCapabilities: ["direct_peer_transport" as const],
				},
				isConnected: true,
				supportsServerCapability: (cap: string) => cap === "direct_peer_transport",
				onMessage: () => () => {},
				onClose: () => () => {},
				request: async (): Promise<DaemonResponse> => ({
					type: "response",
					command: "get_direct_worker_transport",
					success: true,
					data: ticket,
				}),
				close: vi.fn(),
			};
		};

		// 1) Genuine worker with matching workerInstanceId succeeds without socketIdentity
		const genuineServer = await startMockWorkerPipe(expectedInstanceId);
		try {
			const supervisor = makeSupervisor();
			const transport = await createDaemonSessionTransport(supervisor as never, "active-1", false);
			expect(transport).toBeInstanceOf(DaemonRoutedClient);
			expect((transport as DaemonRoutedClient).hasDirectTransport).toBe(true);
			expect(receivedPeerAuthOnServer).toBe(true);
			transport.close();
		} finally {
			await new Promise<void>((resolve) => genuineServer.close(() => resolve()));
		}

		// 2) Hijacked pipe announcing wrong workerInstanceId is rejected BEFORE sending peer_auth token
		const hijackServer = await startMockWorkerPipe("wrong-instance-id");
		try {
			const supervisor = makeSupervisor();
			const transport = await createDaemonSessionTransport(supervisor as never, "active-1", false);
			expect(transport).toBe(supervisor);
			expect(receivedPeerAuthOnServer).toBe(false);
		} finally {
			await new Promise<void>((resolve) => hijackServer.close(() => resolve()));
		}

		// 3) Pipe omitting workerInstanceId on win32 is also rejected before sending peer_auth
		const missingIdServer = await startMockWorkerPipe(undefined);
		try {
			const supervisor = makeSupervisor();
			const transport = await createDaemonSessionTransport(supervisor as never, "active-1", false);
			expect(transport).toBe(supervisor);
			expect(receivedPeerAuthOnServer).toBe(false);
		} finally {
			await new Promise<void>((resolve) => missingIdServer.close(() => resolve()));
		}
	});
});

describe("3. Startup adoption budget and placeholder recovering roster entries", () => {
	it("seeds a placeholder recovering roster entry on loadWorkerDescriptors so list, roster_subscribe, and findWorker see it", async () => {
		const root = createTempDir("prime-recovering-roster-");
		const descriptorDir = join(root, "workers");
		const sessionFile = join(root, "session-alpha.jsonl");
		mkdirSync(descriptorDir, { recursive: true });
		writeFileSync(sessionFile, "");

		const socketPath =
			process.platform === "win32"
				? `\\\\.\\pipe\\prime-test-sup-${randomUUID().slice(0, 8)}`
				: join(root, "supervisor.sock");
		const now = new Date().toISOString();
		writeFileSync(
			join(descriptorDir, "worker-alpha.json"),
			`${JSON.stringify({
				version: 2,
				workerId: "worker-alpha",
				pid: process.pid,
				processStartId: "win:999",
				socketPath:
					process.platform === "win32"
						? `\\\\.\\pipe\\prime-test-worker-${randomUUID().slice(0, 8)}`
						: join(root, "worker-alpha.sock"),
				recoveryJournalPath: join(descriptorDir, "worker-alpha.recovery.jsonl"),
				supervisorSocketPath: socketPath,
				authenticationToken: "token-alpha",
				rootActiveSessionId: "active-alpha",
				rootSessionId: "session-alpha",
				sessionFile,
				createdAt: now,
				updatedAt: now,
				lifecycle: "ready",
				createCommand: { type: "create", sessionPath: sessionFile },
				consecutiveFailures: 0,
			})}\n`,
		);

		const supervisor = new DaemonSupervisor(socketPath, {
			descriptorDir,
			defaultSessionConfig: { agentDir: root, cwd: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			rosterEntriesForClient(): Array<{ agentId: string; statusLabel?: string; summary: SessionSummary }>;
			handleList(client: DaemonSocketClient, command: { type: "list" }): Promise<DaemonResponse>;
			findWorker(
				selector: string,
			): Promise<{ worker: { descriptor: { workerId: string } }; summary: SessionSummary }>;
			markWorkerRosterEntries(worker: unknown, label: "recovering" | "failed" | undefined): void;
			workers: Map<string, { descriptor: { workerId: string; lifecycle: string } }>;
		};

		internals.loadWorkerDescriptors();

		// 1) roster_subscribe immediately sees placeholder recovering entry
		const rosterEntries = internals.rosterEntriesForClient();
		expect(rosterEntries).toHaveLength(1);
		expect(rosterEntries[0]?.statusLabel).toBe("recovering");
		expect(rosterEntries[0]?.summary.activeSessionId).toBe("active-alpha");
		expect(rosterEntries[0]?.summary.sessionFile).toBe(sessionFile);

		// 2) list immediately includes the recovering session instead of vanishing
		const listResponse = await internals.handleList({ id: "client-1" } as DaemonSocketClient, { type: "list" });
		expect(listResponse.success).toBe(true);
		const sessions = listResponse.success ? (listResponse.data as { sessions: SessionSummary[] }).sessions : [];
		expect(sessions).toHaveLength(1);
		expect(sessions[0]).toMatchObject({
			activeSessionId: "active-alpha",
			sessionFile,
			workerState: "recovering",
			statusLabel: "recovering",
		});

		// 3) findWorker matches by BOTH rootActiveSessionId AND normalized sessionFile
		const byId = await internals.findWorker("active-alpha");
		expect(byId.worker.descriptor.workerId).toBe("worker-alpha");
		const byPath = await internals.findWorker(sessionFile);
		expect(byPath.worker.descriptor.workerId).toBe("worker-alpha");

		// 4) markWorkerRosterEntries updates both statusLabel and workerState on the seeded placeholder
		const worker = internals.workers.get("worker-alpha")!;
		internals.markWorkerRosterEntries(worker, "failed");
		expect(internals.rosterEntriesForClient()[0]?.statusLabel).toBe("failed");
		expect(internals.rosterEntriesForClient()[0]?.summary.workerState).toBe("failed");
	});

	it("retires dead-on-startup worker metadata, journals, and coverage when process is already gone with no launchEnv", async () => {
		const root = createTempDir("prime-dead-on-startup-");
		const descriptorDir = join(root, "workers");
		mkdirSync(descriptorDir, { recursive: true });
		const sessionFile = join(root, "dead-session.jsonl");
		writeFileSync(sessionFile, "");
		const socketPath =
			process.platform === "win32"
				? `\\\\.\\pipe\\prime-test-dead-${randomUUID().slice(0, 8)}`
				: join(root, "supervisor.sock");
		const workerSocketPath =
			process.platform === "win32"
				? `\\\\.\\pipe\\prime-test-dead-w-${randomUUID().slice(0, 8)}`
				: join(root, "worker-dead.sock");
		const descriptorPath = join(descriptorDir, "worker-dead.json");
		const recoveryJournalPath = join(descriptorDir, "worker-dead.recovery.jsonl");
		const now = new Date().toISOString();
		writeFileSync(
			descriptorPath,
			JSON.stringify({
				version: 2,
				workerId: "worker-dead",
				pid: 999999,
				socketPath: workerSocketPath,
				recoveryJournalPath,
				orphanProcessJournalPath: join(descriptorDir, "worker-dead.orphans.jsonl"),
				supervisorSocketPath: socketPath,
				authenticationToken: "tok-dead",
				workerInstanceId: "inst-dead",
				rootActiveSessionId: "active-dead",
				rootSessionId: "sess-dead",
				sessionFile,
				sessionDir: root,
				createdAt: now,
				updatedAt: now,
				lifecycle: "ready",
				createCommand: { type: "create", sessionPath: sessionFile },
				consecutiveFailures: 0,
			}),
		);
		writeFileSync(recoveryJournalPath, "");

		const supervisor = new DaemonSupervisor(socketPath, {
			descriptorDir,
			defaultSessionConfig: { cwd: root, agentDir: root, sessionDir: root },
		});
		const internals = supervisor as unknown as {
			loadWorkerDescriptors(): void;
			workers: Map<
				string,
				{ descriptor: { lifecycle: string; lastError?: string }; summaries: Map<string, unknown> }
			>;
			processIdentity: ReturnType<typeof vi.fn>;
			assertRecoveryAllowed: ReturnType<typeof vi.fn>;
			recoverUncertainWorkerOperations: ReturnType<typeof vi.fn>;
			recoverWorker(worker: unknown): Promise<void>;
			sessionFileCovered(path: string): boolean;
			handleList(
				client: unknown,
				command: { id: string; type: "list" },
			): Promise<{ success: boolean; data?: { sessions?: SessionSummary[] } }>;
		};
		internals.processIdentity = vi.fn(() => "gone");
		internals.assertRecoveryAllowed = vi.fn(async () => {});
		internals.recoverUncertainWorkerOperations = vi.fn(async () => {});
		internals.loadWorkerDescriptors();

		const worker = internals.workers.get("worker-dead")!;
		expect(worker.summaries.size).toBe(0);
		expect(internals.sessionFileCovered(sessionFile)).toBe(true);
		await internals.recoverWorker(worker);

		expect(internals.workers.has("worker-dead")).toBe(false);
		expect(existsSync(descriptorPath)).toBe(false);
		expect(existsSync(recoveryJournalPath)).toBe(false);
		expect(internals.sessionFileCovered(sessionFile)).toBe(false);
		const listRes = await internals.handleList({ id: "c1" }, { id: "l1", type: "list" });
		expect(listRes.data?.sessions ?? []).toEqual([]);
	});

	it("does not block supervisor markReady() / daemon_hello behind a hung worker adoption", async () => {
		const root = createTempDir("prime-startup-budget-");
		const descriptorDir = join(root, "workers");
		const registryDir = join(root, "registry");
		const sessionFile = join(root, "hung-session.jsonl");
		mkdirSync(descriptorDir, { recursive: true });
		mkdirSync(registryDir, { recursive: true });
		writeFileSync(sessionFile, "");
		vi.stubEnv("PRIME_AGENT_INTERNAL_DAEMON_SUPERVISOR_REGISTRY_DIR", registryDir);

		const socketPath =
			process.platform === "win32"
				? `\\\\.\\pipe\\prime-test-startup-${randomUUID().slice(0, 10)}`
				: join(root, "supervisor.sock");
		const now = new Date().toISOString();
		writeFileSync(
			join(descriptorDir, "worker-hung.json"),
			`${JSON.stringify({
				version: 2,
				workerId: "worker-hung",
				pid: process.pid,
				processStartId: "win:hung",
				socketPath:
					process.platform === "win32"
						? `\\\\.\\pipe\\prime-test-hung-worker-${randomUUID().slice(0, 8)}`
						: join(root, "worker-hung.sock"),
				recoveryJournalPath: join(descriptorDir, "worker-hung.recovery.jsonl"),
				supervisorSocketPath: socketPath,
				authenticationToken: "token-hung",
				rootActiveSessionId: "active-hung",
				rootSessionId: "session-hung",
				sessionFile,
				createdAt: now,
				updatedAt: now,
				lifecycle: "ready",
				createCommand: { type: "create", sessionPath: sessionFile },
				consecutiveFailures: 0,
			})}\n`,
		);

		const supervisor = new DaemonSupervisor(socketPath, {
			descriptorDir,
			defaultSessionConfig: { agentDir: root, cwd: root },
		});
		// Simulate a worker whose adoption hangs forever (e.g. wedged process)
		const neverResolves = new Promise<void>(() => {});
		vi.spyOn(
			supervisor as unknown as { adoptOrRecoverWorker: () => Promise<void> },
			"adoptOrRecoverWorker",
		).mockReturnValue(neverResolves);

		const startedAt = Date.now();
		await supervisor.start();
		const elapsedMs = Date.now() - startedAt;

		try {
			// Bounded by SUPERVISOR_STARTUP_ADOPTION_BUDGET_MS (~5s), never 90 seconds
			expect(elapsedMs).toBeLessThan(SUPERVISOR_STARTUP_ADOPTION_BUDGET_MS + 4_000);

			const client = new DaemonClient(socketPath);
			try {
				await client.connect(2000);
				const hello = await client.waitForHello(2000);
				expect(hello.type).toBe("daemon_hello");
				const list = await client.request({ type: "list" }, 3000);
				expect(list.success).toBe(true);
				const listedSessions = list.success ? (list.data as { sessions: SessionSummary[] }).sessions : [];
				expect(
					listedSessions.some((s) => s.activeSessionId === "active-hung" && s.statusLabel === "recovering"),
				).toBe(true);
			} finally {
				client.close();
			}
		} finally {
			await (supervisor as unknown as { cleanupSupervisorResources(): Promise<void> }).cleanupSupervisorResources();
		}
		// test-policy: allow explicit-test-timeout -- verifies real 5s SUPERVISOR_STARTUP_ADOPTION_BUDGET_MS over live IPC
	}, 20_000);
});

describe("4. Bounded recovery probes, wedged worker force-reclaim, create reopen, and kill while recovering", () => {
	it("uses fast probe timeout in recoverWorker and force-reclaims verified unresponsive worker after bounded rounds", async () => {
		vi.useFakeTimers();
		const connectWorker = vi.fn(async () => {
			throw new DaemonWorkerProbeTimeoutError("Timed out waiting for daemon worker hello");
		});
		const stopWorker = vi.fn(async () => {});
		const worker = {
			descriptor: {
				workerId: "worker-wedged",
				pid: process.pid,
				processStartId: "verified-start-id",
				rootActiveSessionId: "active-wedged",
				createCommand: { type: "create" as const },
				lifecycle: "recovering" as string,
				consecutiveFailures: 0,
				lastError: undefined as string | undefined,
			},
			client: undefined,
			intentionalStop: false,
			stopRevision: 0,
			deferredRecoveryRounds: 2,
		};
		const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
			workers: new Map([[worker.descriptor.workerId, worker]]),
			shuttingDown: false,
			connectWorker,
			stopWorker,
			processIdentity: vi.fn(() => "current"),
			persistWorker: vi.fn(),
			markWorkerRosterEntries: vi.fn(),
			log: vi.fn(),
			assertRecoveryAllowed: vi.fn(async () => {}),
		}) as {
			recoverWorker(target: typeof worker): Promise<void>;
		};

		const recovery = supervisor.recoverWorker(worker);
		await vi.advanceTimersByTimeAsync(6250);
		await recovery;
		await Promise.resolve();

		expect(connectWorker).toHaveBeenCalledTimes(3);
		expect(connectWorker).toHaveBeenCalledWith(worker, WORKER_RECOVERY_PROBE_TIMEOUT_MS);
		expect(WORKER_ADOPTION_PROBE_TIMEOUT_MS).toBeLessThanOrEqual(5_000);
		expect(WORKER_RECOVERY_PROBE_TIMEOUT_MS).toBeLessThanOrEqual(5_000);
		expect(worker.descriptor.lifecycle).toBe("failed");
		expect(stopWorker).toHaveBeenCalledWith(worker, true, true);
	});

	it("reclaims an unresponsive wedged worker on create and launches a fresh worker instead of throwing assigned root session is missing", async () => {
		const sessionPath = join(createTempDir("prime-reopen-"), "wedged.jsonl");
		writeFileSync(sessionPath, "");
		const wedgedWorker = {
			descriptor: {
				workerId: "worker-wedged-create",
				pid: process.pid,
				processStartId: "verified-start-id",
				rootActiveSessionId: "active-wedged-create",
				sessionFile: sessionPath,
				createCommand: { type: "create" as const, sessionPath },
				lifecycle: "failed" as string,
				consecutiveFailures: 3,
				lastError: "Timed out waiting for daemon worker hello",
			},
			client: undefined,
			summaries: new Map(),
			intentionalStop: false,
			stopRevision: 0,
			deferredRecoveryRounds: 3,
		};
		const freshWorker = {
			descriptor: {
				workerId: "worker-fresh",
				pid: process.pid,
				rootActiveSessionId: "active-fresh",
				sessionFile: sessionPath,
				lifecycle: "ready",
			},
			client: {},
		};
		const workers = new Map<string, unknown>([[wedgedWorker.descriptor.workerId, wedgedWorker]]);
		const stopWorker = vi.fn(async (target: typeof wedgedWorker) => {
			workers.delete(target.descriptor.workerId);
		});
		const launchWorker = vi.fn(async () => freshWorker);
		const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
			workers,
			openingWorkers: new Map(),
			catalogOpeningWorkers: new Map(),
			defaultSessionConfig: {},
			shuttingDown: false,
			processIdentity: vi.fn(() => "current"),
			recoverWorker: vi.fn(async () => {
				wedgedWorker.descriptor.lifecycle = "failed";
				wedgedWorker.descriptor.consecutiveFailures++;
			}),
			stopWorker,
			launchWorker,
			persistWorker: vi.fn(),
			log: vi.fn(),
		}) as {
			createOrReuseWorker(
				clientId: string,
				command: { type: "create"; sessionPath: string },
			): Promise<typeof freshWorker>;
		};

		const result = await supervisor.createOrReuseWorker("client-1", { type: "create", sessionPath });
		expect(result).toBe(freshWorker);
		expect(stopWorker).toHaveBeenCalledWith(wedgedWorker, true, true);
		expect(launchWorker).toHaveBeenCalledOnce();
	});

	it("reuses a healthy IPC-responsive worker (e.g. busy in Python) on create without force-killing it", async () => {
		const sessionPath = join(createTempDir("prime-healthy-reuse-"), "busy-python.jsonl");
		writeFileSync(sessionPath, "");
		const rootSummary = {
			id: "active-healthy-py",
			activeSessionId: "active-healthy-py",
			sessionId: "session-healthy-py",
			sessionFile: sessionPath,
			cwd: tmpdir(),
			lifecycle: "live",
			activity: "working",
			isSessionActive: true,
			isStreaming: false,
			isCompacting: false,
			attachedClients: 0,
			messageCount: 1,
			sessionActions: { queuedCount: 0, steering: [], followUps: [] },
		} as unknown as SessionSummary;
		const healthyWorker = {
			descriptor: {
				workerId: "worker-healthy-py",
				pid: process.pid,
				processStartId: "verified-start-id",
				rootActiveSessionId: "active-healthy-py",
				sessionFile: sessionPath,
				createCommand: { type: "create" as const, sessionPath },
				lifecycle: "recovering" as string,
				consecutiveFailures: 0,
			},
			client: undefined as object | undefined,
			summaries: new Map<string, SessionSummary>(),
			intentionalStop: false,
			stopRevision: 0,
		};
		const stopWorker = vi.fn(async () => {});
		const launchWorker = vi.fn(async () => {
			throw new Error("should not spawn replacement for healthy worker");
		});
		const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
			workers: new Map([[healthyWorker.descriptor.workerId, healthyWorker]]),
			openingWorkers: new Map(),
			catalogOpeningWorkers: new Map(),
			defaultSessionConfig: {},
			shuttingDown: false,
			processIdentity: vi.fn(() => "current"),
			recoverWorker: vi.fn(async () => {
				// Worker IPC answers hello promptly even while running a heavy Python cell.
				healthyWorker.descriptor.lifecycle = "ready";
				healthyWorker.client = {};
				healthyWorker.summaries.set("active-healthy-py", rootSummary);
				(
					supervisor as unknown as { syncRosterFromWorkerSummaries(w: typeof healthyWorker): void }
				).syncRosterFromWorkerSummaries(healthyWorker);
			}),
			stopWorker,
			launchWorker,
			persistWorker: vi.fn(),
			log: vi.fn(),
		}) as {
			createOrReuseWorker(
				clientId: string,
				command: { type: "create"; sessionPath: string },
			): Promise<typeof healthyWorker>;
		};

		const result = await supervisor.createOrReuseWorker("client-1", { type: "create", sessionPath });
		expect(result).toBe(healthyWorker);
		expect(stopWorker).not.toHaveBeenCalled();
		expect(launchWorker).not.toHaveBeenCalled();
	});

	it("allows explicit kill on a stuck recovering worker instead of rejecting with DaemonSessionRecoveringError", async () => {
		const worker = {
			descriptor: {
				workerId: "worker-stuck-kill",
				pid: process.pid,
				processStartId: "verified-start-id",
				rootActiveSessionId: "active-stuck-kill",
				lifecycle: "recovering" as const,
			},
			client: undefined,
			intentionalStop: false,
			stopRevision: 0,
		};
		const stopWorker = vi.fn(async () => {});
		const persistWorkerStopTombstone = vi.fn();
		const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
			workers: new Map([[worker.descriptor.workerId, worker]]),
			workerStopCounts: new Map(),
			findWorkerForClient: vi.fn(async () => {
				throw new DaemonSessionRecoveringError("active-stuck-kill");
			}),
			isWorkerAccessibleToClient: () => true,
			persistWorkerStopTombstone,
			stopWorker,
		}) as {
			handleCommand(
				client: DaemonSocketClient,
				command: { id: string; type: "kill"; activeSessionId: string },
			): Promise<DaemonResponse>;
		};

		const response = await supervisor.handleCommand({ id: "client-1" } as DaemonSocketClient, {
			id: "cmd-kill-1",
			type: "kill",
			activeSessionId: "active-stuck-kill",
		});

		expect(response).toMatchObject({ id: "cmd-kill-1", type: "response", command: "kill", success: true });
		expect(persistWorkerStopTombstone).toHaveBeenCalledWith(worker, true);
		expect(stopWorker).toHaveBeenCalledWith(worker, true, true, true);
	});
});

describe("5. Backpressure, framing limits, timeout isolation, execute_python contract, journal & lease cache", () => {
	it("enforces 256 MiB framing limit and supports PrivateFramedChannel pause/resume without frame loss", async () => {
		expect(DEFAULT_PRIVATE_FRAME_LIMITS.maxPayloadBytes).toBe(256 * 1024 * 1024);

		type Header = { seq: number };
		const isHeader = (v: unknown): v is Header =>
			typeof v === "object" && v !== null && typeof (v as Header).seq === "number";
		const stream = new PassThrough();
		const channel = new PrivateFramedChannel<Header>(stream, isHeader);
		const received: number[] = [];

		channel.onFrame((frame) => {
			received.push(frame.header.seq);
			if (frame.header.seq === 1) {
				channel.pause();
			}
		});

		const combined = Buffer.concat([
			encodePrivateFrame({ seq: 1 }, Buffer.from("one")),
			encodePrivateFrame({ seq: 2 }, Buffer.from("two")),
			encodePrivateFrame({ seq: 3 }, Buffer.from("three")),
		]);
		stream.write(combined);

		expect(channel.isPaused).toBe(true);
		expect(received).toEqual([1]);

		channel.resume();
		expect(channel.isPaused).toBe(false);
		expect(received).toEqual([1, 2, 3]);
		channel.close();
	});

	it("drops ephemeral tool_execution_update and user_python_output under backpressure without resync thrashing and destroys stalled 64MiB sockets", () => {
		const activeSessionId = "active-bp-1";
		const destroy = vi.fn();
		const write = vi.fn(() => false);
		const client = {
			id: "client-bp",
			socket: { destroyed: false, writableLength: 0, write, destroy },
			attachedActiveSessionIds: new Set([activeSessionId]),
			catchupActiveSessionIds: new Set<string>(),
			backpressured: true,
			supportsExtensionUi: false,
			capabilities: new Set(),
		} as unknown as DaemonSocketClient;
		const worker = {
			snapshotCache: new Map(),
			transcriptCaches: new Map(),
		};
		const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
			clients: new Set([client]),
			streamReconstructor: { observe: vi.fn() },
			invalidateWorkerSnapshot: vi.fn(),
			log: vi.fn(),
		}) as {
			handleWorkerFrame(target: typeof worker, frame: PrivateFrame<DaemonWorkerFrameHeader>): void;
			writeSerialized(target: DaemonSocketClient, line: string): boolean;
		};

		for (const eventType of ["tool_execution_update", "user_python_output"]) {
			supervisor.handleWorkerFrame(worker, {
				header: { kind: "outbound", outboundType: "session_event", activeSessionId, sessionEventType: eventType },
				payload: Buffer.from(
					`${JSON.stringify({ type: "session_event", activeSessionId, event: { type: eventType } })}\n`,
				),
			});
		}

		expect(write).not.toHaveBeenCalled();
		expect(client.catchupActiveSessionIds).toEqual(new Set());

		// Hard 64 MiB ceiling destroys stalled client socket instead of OOMing supervisor
		(client.socket as unknown as { writableLength: number }).writableLength = 64 * 1024 * 1024;
		expect(supervisor.writeSerialized(client, "payload\n")).toBe(false);
		expect(destroy).toHaveBeenCalledOnce();

		// Verify AgentDaemon (worker/standalone) also drops ephemeral events under backpressure without resync
		const daemonWrite = vi.fn(() => false);
		const daemonDestroy = vi.fn();
		const daemonClient = {
			id: "daemon-client-bp",
			socket: { destroyed: false, writableLength: 0, write: daemonWrite, destroy: daemonDestroy },
			attachedActiveSessionIds: new Set([activeSessionId]),
			catchupActiveSessionIds: new Set<string>(),
			backpressured: true,
			transport: "jsonl",
			supportsExtensionUi: false,
			capabilities: new Set(),
		} as unknown as DaemonSocketClient;
		const daemon = Object.assign(Object.create(AgentDaemon.prototype), {
			options: {},
			clients: new Set([daemonClient]),
			log: vi.fn(),
		}) as {
			broadcastToSession(state: ActiveSessionState, message: unknown): void;
			writeSerialized(target: DaemonSocketClient, line: string, message: unknown): boolean;
		};
		const state = {
			activeSessionId,
			eventGeneration: "gen-bp",
			lastEventSequence: 0,
			clients: new Set([daemonClient]),
		} as unknown as ActiveSessionState;

		daemon.broadcastToSession(state, {
			type: "session_event",
			activeSessionId,
			event: { type: "tool_execution_update", toolCallId: "t1", toolName: "bash", args: {}, partialResult: {} },
		});
		daemon.broadcastToSession(state, {
			type: "session_event",
			activeSessionId,
			event: { type: "user_python_output", chunk: "hi", name: "stdout" },
		});
		expect(daemonWrite).not.toHaveBeenCalled();
		expect(daemonClient.catchupActiveSessionIds).toEqual(new Set());

		(daemonClient.socket as unknown as { writableLength: number }).writableLength = 64 * 1024 * 1024;
		expect(daemon.writeSerialized(daemonClient, "line\n", { type: "heartbeats_changed" })).toBe(false);
		expect(daemonDestroy).toHaveBeenCalledOnce();
	});

	it("bounds timeouts on fast control/silent-inspect commands while keeping prompt/wait_for_idle/user execute_python unbounded", () => {
		expect(workerRequestTimeoutMs({ type: "execute_python", silent: true, failIfBusy: true })).toBe(
			WORKER_CONTROL_REQUEST_TIMEOUT_MS,
		);
		expect(workerRequestTimeoutMs({ type: "get_queue" })).toBe(WORKER_CONTROL_REQUEST_TIMEOUT_MS);
		expect(workerRequestTimeoutMs({ type: "get_state" })).toBe(WORKER_CONTROL_REQUEST_TIMEOUT_MS);
		expect(workerRequestTimeoutMs({ type: "get_kernel_status" })).toBe(WORKER_CONTROL_REQUEST_TIMEOUT_MS);
		expect(isDaemonMutatingCommand({ type: "get_kernel_status" })).toBe(false);
		expect(workerRequestTimeoutMs({ type: "get_connection_state" })).toBe(WORKER_CONTROL_REQUEST_TIMEOUT_MS);
		expect(workerRequestTimeoutMs({ type: "get_session_stats" })).toBe(WORKER_CONTROL_REQUEST_TIMEOUT_MS);
		expect(workerRequestTimeoutMs({ type: "abort" })).toBe(WORKER_CONTROL_REQUEST_TIMEOUT_MS);

		// Heavy/long-running jobs (including Desktop /py cells which send silent: true without failIfBusy) keep the 24h budget
		const dayMs = 24 * 60 * 60 * 1000;
		expect(workerRequestTimeoutMs({ type: "prompt" })).toBe(dayMs);
		expect(workerRequestTimeoutMs({ type: "wait_for_idle" })).toBe(dayMs);
		expect(workerRequestTimeoutMs({ type: "execute_python" })).toBe(dayMs);
		expect(workerRequestTimeoutMs({ type: "execute_python", silent: false })).toBe(dayMs);
		expect(workerRequestTimeoutMs({ type: "execute_python", silent: true })).toBe(dayMs);
	});

	it("forwards failIfBusy and client-disconnect AbortSignal to runUserPython and maps KernelBusyError cleanly", async () => {
		const socket = Object.assign(new EventEmitter(), { destroyed: false }) as unknown as Socket;
		const client = { id: "client-py", socket } as DaemonSocketClient;
		let capturedOpts: { silent?: boolean; runId?: string; failIfBusy?: boolean; signal?: AbortSignal } | undefined;

		const busyError = new Error("busy running another cell");
		busyError.name = "KernelBusyError";

		const runUserPython = vi
			.fn()
			.mockImplementationOnce(async (_code: string, opts: typeof capturedOpts) => {
				capturedOpts = opts;
				throw busyError;
			})
			.mockImplementationOnce(async (_code: string, opts: typeof capturedOpts) => {
				capturedOpts = opts;
				return new Promise((resolve) => {
					opts?.signal?.addEventListener("abort", () =>
						resolve({ stdout: "", stderr: "", status: "aborted", durationMs: 1 }),
					);
				});
			});

		const daemon = Object.assign(Object.create(AgentDaemon.prototype), {
			getSessionState: () => ({ runtime: { session: { runUserPython } } }) as unknown as ActiveSessionState,
			scheduleRosterFlush: vi.fn(),
		}) as {
			handleCommand(
				target: DaemonSocketClient,
				command: {
					id: string;
					type: "execute_python";
					activeSessionId: string;
					code: string;
					silent?: boolean;
					failIfBusy?: boolean;
				},
			): Promise<DaemonResponse>;
		};

		const busyResponse = await daemon.handleCommand(client, {
			id: "py-1",
			type: "execute_python",
			activeSessionId: "active-1",
			code: "1+1",
			silent: true,
			failIfBusy: true,
		});
		expect(capturedOpts?.failIfBusy).toBe(true);
		expect(capturedOpts?.silent).toBe(true);
		expect(capturedOpts?.signal?.aborted).toBe(false);
		expect(busyResponse.success).toBe(false);
		if (!busyResponse.success) {
			expect(busyResponse.error).toContain("Kernel is busy");
		}

		const inflight = daemon.handleCommand(client, {
			id: "py-2",
			type: "execute_python",
			activeSessionId: "active-1",
			code: "import time; time.sleep(60)",
			silent: true,
		});
		await Promise.resolve();
		expect(capturedOpts?.signal?.aborted).toBe(false);
		socket.emit("close");
		const abortedResponse = await inflight;
		expect(capturedOpts?.signal?.aborted).toBe(true);
		expect(abortedResponse.success).toBe(true);
	});

	it("forwards execute_python timeoutMs/runId, validates abort_python runId, and bounds workerRequestTimeoutMs", async () => {
		const runUserPython = vi.fn(async () => ({ stdout: "", stderr: "", status: "ok" as const, durationMs: 1 }));
		const abortUserPython = vi.fn();
		const client = {
			id: "client-py-boundary",
			socket: Object.assign(new EventEmitter(), { destroyed: false }) as unknown as Socket,
		} as DaemonSocketClient;
		const daemon = Object.assign(Object.create(AgentDaemon.prototype), {
			getSessionState: () =>
				({ runtime: { session: { runUserPython, abortUserPython } } }) as unknown as ActiveSessionState,
			scheduleRosterFlush: vi.fn(),
		}) as { handleCommand(target: DaemonSocketClient, command: Record<string, unknown>): Promise<DaemonResponse> };
		const send = (cmd: Record<string, unknown>) =>
			daemon.handleCommand(client, { activeSessionId: "active-1", ...cmd });

		const okRun = await send({
			id: "p1",
			type: "execute_python",
			code: "1+1",
			silent: true,
			runId: "run-1",
			timeoutMs: 250,
		});
		expect(okRun.success).toBe(true);
		expect(runUserPython).toHaveBeenCalledWith(
			"1+1",
			expect.objectContaining({ silent: true, runId: "run-1", timeoutMs: 250 }),
		);

		const badAbort = await send({ id: "p2", type: "abort_python", runId: "" });
		expect(badAbort.success).toBe(false);
		expect(abortUserPython).not.toHaveBeenCalled();

		const okAbort = await send({ id: "p3", type: "abort_python", runId: "run-1" });
		expect(okAbort.success).toBe(true);
		expect(abortUserPython).toHaveBeenCalledWith("run-1");

		expect(
			workerRequestTimeoutMs({ type: "execute_python", silent: true, failIfBusy: true, timeoutMs: 60_000 }),
		).toBe(65_000);
		expect(workerRequestTimeoutMs({ type: "execute_python", timeoutMs: 5_000 })).toBe(10_000);
		expect(workerRequestTimeoutMs({ type: "execute_python", silent: true, failIfBusy: true })).toBe(45_000);
	});
	it("excludes silent execute_python from isDaemonMutatingCommand and compacts/expires CommandRecoveryJournal", () => {
		expect(isDaemonMutatingCommand({ type: "execute_python", silent: true })).toBe(false);
		expect(isDaemonMutatingCommand({ type: "execute_python", silent: false })).toBe(true);
		expect(isDaemonMutatingCommand({ type: "execute_python" })).toBe(true);

		const dir = createTempDir("prime-journal-resilience-");
		const journalPath = join(dir, "command-journal.jsonl");
		let now = 1_000_000;
		const journal = new CommandRecoveryJournal(journalPath, {
			compactAfterBytes: 1024,
			unackedEntryTtlMs: 60_000,
			maxResponseBytes: 512,
			now: () => now,
		});

		// 1) Stale completed unacked entry expires after TTL; live in-process pending entry never expires
		journal.begin("c1", "live-long-cmd", "prompt");
		journal.begin("c1", "old-completed", "prompt");
		journal.recordResult("c1", "old-completed", {
			id: "old-completed",
			type: "response",
			command: "prompt",
			success: true,
			data: { text: "ok" },
		});

		// 2) Oversized response stays in memory for retry without bloating disk
		journal.begin("c1", "huge-cmd", "execute_python");
		journal.recordResult("c1", "huge-cmd", {
			id: "huge-cmd",
			type: "response",
			command: "execute_python",
			success: true,
			data: { stdout: "x".repeat(2000) },
		});
		expect(journal.lookup("c1", "huge-cmd")?.status).toBe("complete");
		expect(statSync(journalPath).size).toBeLessThan(1500);

		// Advance past TTL: old-completed expires, live-long-cmd stays pending so recordResult still works!
		now += 65_000;
		expect(journal.lookup("c1", "old-completed")).toBeUndefined();
		expect(journal.lookup("c1", "live-long-cmd")).toEqual({ status: "pending" });

		// 3) Byte-size threshold triggers compaction on write
		journal.recordResult("c1", "live-long-cmd", {
			id: "live-long-cmd",
			type: "response",
			command: "prompt",
			success: true,
			data: { padding: "p".repeat(200) },
		});
		const sizeAfterCompact = statSync(journalPath).size;
		expect(sizeAfterCompact).toBeLessThan(1024);

		// 4) Reloading after crash compacts dead/corrupt lines and expires stale boot-loaded pending records
		writeFileSync(journalPath, `${"corrupt-line\n".repeat(20)}${"x".repeat(200)}\n`);
		const reloaded = new CommandRecoveryJournal(journalPath, {
			compactAfterBytes: 1024,
			unackedEntryTtlMs: 60_000,
			now: () => now,
		});
		expect(reloaded.lookup("c1", "live-long-cmd")).toBeUndefined();
		expect(statSync(journalPath).size).toBe(0);
	});

	it("caches getWindowsProcessStartId with TTL and invalidates immediately when process dies", () => {
		let calls = 0;
		let now = 10_000;
		let alive = true;
		const query = () => {
			calls++;
			return "638880485801234567\r\n";
		};

		expect(getWindowsProcessStartId(7777, query, { useCache: true, ttlMs: 5_000, now, isAlive: () => alive })).toBe(
			"win:638880485801234567",
		);
		expect(calls).toBe(1);

		// Repeated poll inside TTL hits cache without spawning powershell.exe
		now += 2_000;
		expect(getWindowsProcessStartId(7777, query, { useCache: true, ttlMs: 5_000, now, isAlive: () => alive })).toBe(
			"win:638880485801234567",
		);
		expect(calls).toBe(1);

		// bypassCache forces a fresh lookup
		expect(
			getWindowsProcessStartId(7777, query, {
				useCache: true,
				bypassCache: true,
				ttlMs: 5_000,
				now,
				isAlive: () => alive,
			}),
		).toBe("win:638880485801234567");
		expect(calls).toBe(2);

		// TTL expiration refreshes from OS
		now += 6_000;
		expect(getWindowsProcessStartId(7777, query, { useCache: true, ttlMs: 5_000, now, isAlive: () => alive })).toBe(
			"win:638880485801234567",
		);
		expect(calls).toBe(3);

		// Process death invalidates cache immediately without calling query
		alive = false;
		expect(
			getWindowsProcessStartId(7777, query, { useCache: true, ttlMs: 5_000, now, isAlive: () => alive }),
		).toBeUndefined();
		expect(calls).toBe(3);
	});

	it("ReplKernelManager.getStatusSnapshot reports not_started, starting, idle, executing, repairing, and shutdown accurately", () => {
		const manager = new ReplKernelManager({ cwd: process.cwd() });
		const internal = manager as unknown as Record<string, unknown>;

		// 1) Newly created manager -> not_started
		expect(manager.getStatusSnapshot()).toEqual({
			state: "not_started",
			busy: false,
			queuedCount: 0,
			backgroundBashCount: 0,
			completedExecutions: 0,
		});

		// 2) Startup in progress -> starting
		internal.state = "starting";
		internal.startPromise = Promise.resolve();
		expect(manager.getStatusSnapshot().state).toBe("starting");

		// 3) Running and idle (even while memoized startPromise stays defined) -> idle with pid
		internal.state = "running";
		internal.child = { pid: 9876 };
		internal.completedExecutions = 4;
		(internal.backgroundBashHandles as Map<string, number>).set("bg-1", 1);
		expect(manager.getStatusSnapshot()).toEqual({
			state: "idle",
			pid: 9876,
			busy: false,
			queuedCount: 0,
			backgroundBashCount: 1,
			completedExecutions: 4,
		});

		// 4) Executing cell -> executing, busy: true, queuedCount, compacted <= 160 char codePreview
		const longCode = `import time\n   ${"x = 1234567890; ".repeat(20)}`;
		const startedAt = Date.now() - 250;
		internal.pendingQueueCount = 2;
		internal.activeExecution = {
			requestId: "req-1",
			code: longCode,
			started: startedAt,
			opts: { internal: false },
		};
		const execSnapshot = manager.getStatusSnapshot();
		expect(execSnapshot.state).toBe("executing");
		expect(execSnapshot.busy).toBe(true);
		expect(execSnapshot.pid).toBe(9876);
		expect(execSnapshot.queuedCount).toBe(2);
		expect(execSnapshot.backgroundBashCount).toBe(1);
		expect(execSnapshot.completedExecutions).toBe(4);
		expect(execSnapshot.activeExecution).toBeDefined();
		expect(execSnapshot.activeExecution?.startedAt).toBe(startedAt);
		expect(execSnapshot.activeExecution?.elapsedMs).toBeGreaterThanOrEqual(0);
		expect(execSnapshot.activeExecution?.internal).toBe(false);
		expect(execSnapshot.activeExecution?.codePreview.includes("\n")).toBe(false);
		expect(execSnapshot.activeExecution?.codePreview.length ?? 0).toBeLessThanOrEqual(160);
		expect(execSnapshot.activeExecution?.codePreview.startsWith("import time x = 1234567890;")).toBe(true);

		// 5) Repairing takes precedence over executing/idle
		internal.pendingRebootstrap = true;
		expect(manager.getStatusSnapshot().state).toBe("repairing");
		expect(manager.getStatusSnapshot().busy).toBe(true);

		// 6) Shutdown reports shutdown and surfaces startupProtocolError as lastError
		internal.activeExecution = undefined;
		internal.pendingQueueCount = 0;
		internal.state = "shutdown";
		internal.startupProtocolError = new Error("bad ready frame");
		const shutdownSnap = manager.getStatusSnapshot();
		expect(shutdownSnap.state).toBe("shutdown");
		expect(shutdownSnap.busy).toBe(false);
		expect(shutdownSnap.lastError).toBe("bad ready frame");
	});

	it("daemon-mode get_kernel_status handler returns session.getKernelStatus()", async () => {
		const socket = Object.assign(new EventEmitter(), { destroyed: false }) as unknown as Socket;
		const client = { id: "client-kstat", socket } as DaemonSocketClient;
		const expectedStatus = {
			state: "executing" as const,
			pid: 5150,
			busy: true,
			queuedCount: 1,
			backgroundBashCount: 0,
			completedExecutions: 3,
			activeExecution: {
				startedAt: 1700000000000,
				elapsedMs: 1200,
				codePreview: "print(123)",
				internal: false,
			},
		};
		const getKernelStatus = vi.fn(() => expectedStatus);
		const daemon = Object.assign(Object.create(AgentDaemon.prototype), {
			getSessionState: () => ({ runtime: { session: { getKernelStatus } } }) as unknown as ActiveSessionState,
		}) as {
			handleCommand(
				target: DaemonSocketClient,
				command: { id: string; type: "get_kernel_status"; activeSessionId: string },
			): Promise<DaemonResponse>;
		};

		const response = await daemon.handleCommand(client, {
			id: "kstat-1",
			type: "get_kernel_status",
			activeSessionId: "active-1",
		});
		expect(getKernelStatus).toHaveBeenCalledOnce();
		expect(response).toEqual({
			id: "kstat-1",
			type: "response",
			command: "get_kernel_status",
			success: true,
			data: expectedStatus,
		});
	});
});
