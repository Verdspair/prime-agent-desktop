import { randomUUID } from "node:crypto";
import { EventEmitter } from "node:events";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createConnection, createServer, type Server, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { type AgentRosterEntry, workerRosterEntryFromSummary } from "../src/modes/daemon/agent-roster.js";
import { type DaemonCommandBody, DaemonSocketClosedError } from "../src/modes/daemon/daemon-client.js";
import type { DaemonOutbound, DaemonResponse } from "../src/modes/daemon/daemon-protocol.js";
import type { SessionSummary } from "../src/modes/daemon/daemon-session-list.js";
import { DaemonSupervisor } from "../src/modes/daemon/daemon-supervisor.js";
import {
	acquireDaemonShutdownAdmission,
	DaemonShutdownAdmissionError,
} from "../src/modes/daemon/daemon-supervisor-ownership.js";
import { DaemonWorkerClient, DaemonWorkerProbeTimeoutError } from "../src/modes/daemon/daemon-worker-client.js";
import { type DaemonClientLike, SupervisorLink } from "../src/modes/daemon/supervisor-link.js";
import { WorkerRecoveryJournal } from "../src/modes/daemon/worker-recovery-journal.js";
import * as atomicFileModule from "../src/utils/atomic-file.js";

const REGISTRY_DIR_ENV = "PRIME_AGENT_INTERNAL_DAEMON_SUPERVISOR_REGISTRY_DIR";

function createDeferred<T>() {
	let resolve!: (value: T | PromiseLike<T>) => void;
	let reject!: (reason?: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

function makeSummary(overrides: Partial<SessionSummary> & { id: string }): SessionSummary {
	const { id, ...rest } = overrides;
	return {
		id,
		activeSessionId: id,
		sessionId: rest.sessionId ?? `${id}-session`,
		lifecycle: "live",
		activity: "idle",
		isSessionActive: false,
		cwd: "/tmp/project",
		isStreaming: false,
		isCompacting: false,
		attachedClients: 0,
		messageCount: 1,
		sessionActions: { queuedCount: 0, steering: [], followUps: [] },
		...rest,
	};
}

describe("DaemonSupervisor reliability fixes (Batch 2F)", () => {
	const tempDirs: string[] = [];
	const openServers: Server[] = [];
	const openSockets: Socket[] = [];
	const previousRegistryDir = process.env[REGISTRY_DIR_ENV];

	afterEach(() => {
		vi.restoreAllMocks();
		vi.useRealTimers();
		if (previousRegistryDir === undefined) {
			delete process.env[REGISTRY_DIR_ENV];
		} else {
			process.env[REGISTRY_DIR_ENV] = previousRegistryDir;
		}
		for (const socket of openSockets.splice(0)) {
			socket.destroy();
		}
		for (const server of openServers.splice(0)) {
			try {
				server.close();
			} catch {
				// Best-effort cleanup.
			}
		}
		for (const dir of tempDirs.splice(0)) {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	function createTempDir(prefix: string): string {
		const dir = mkdtempSync(join(tmpdir(), prefix));
		tempDirs.push(dir);
		return dir;
	}

	describe("Bug 1: DaemonSupervisor.shutdown() bounds server.close() and destroys stalled sockets", () => {
		it("destroys half-open client sockets on grace timeout, releases leases/ownership, and unregisters signal handlers last", async () => {
			vi.useFakeTimers();
			const root = createTempDir("prime-b2f-shutdown-");
			const cacheRoot = join(root, "snapshot-cache");
			mkdirSync(cacheRoot, { recursive: true });
			writeFileSync(join(cacheRoot, "stale.bin"), "data");

			const supervisor = new DaemonSupervisor(join(root, "supervisor.sock"), {
				defaultSessionConfig: { agentDir: root, cwd: root },
				descriptorDir: join(root, "workers"),
			});

			const events: string[] = [];
			const clientSocket = {
				destroyed: false,
				write: vi.fn(() => true),
				end: vi.fn(() => {
					events.push("socket.end");
				}),
				destroy: vi.fn(() => {
					clientSocket.destroyed = true;
					events.push("socket.destroy");
				}),
			};
			const client = {
				id: "stalled-client",
				socket: clientSocket,
				detachInput: vi.fn(() => {
					events.push("detachInput");
				}),
			};
			const leaseRelease = vi.fn(async () => {
				events.push("lease.release");
			});
			const ownershipRelease = vi.fn(async () => {
				events.push("ownership.release");
			});
			const signalCleanup = vi.fn(() => {
				events.push("signal.cleanup");
			});

			const internals = supervisor as unknown as {
				clients: Set<typeof client>;
				server: { close: ReturnType<typeof vi.fn> };
				catalog: { stop: ReturnType<typeof vi.fn> };
				socketLease: { release: typeof leaseRelease } | undefined;
				ownership: { release: typeof ownershipRelease } | undefined;
				signalCleanupHandlers: Array<() => void>;
				snapshotCacheRoot: string;
				cleanupSocket(): void;
				shutdown(exitCode: number, stopWorkers: boolean): Promise<never>;
				log: ReturnType<typeof vi.fn>;
			};

			internals.clients.add(client);
			// Simulate a net.Server whose close callback never fires because a peer stays half-open.
			const serverClose = vi.fn(() => {
				events.push("server.close");
			});
			internals.server = { close: serverClose };
			internals.catalog = { stop: vi.fn(async () => undefined) };
			internals.socketLease = { release: leaseRelease };
			internals.ownership = { release: ownershipRelease };
			internals.signalCleanupHandlers.push(signalCleanup);
			internals.snapshotCacheRoot = cacheRoot;
			internals.log = vi.fn();
			const cleanupSocketSpy = vi.spyOn(internals, "cleanupSocket").mockImplementation(() => {
				events.push("cleanupSocket");
			});
			const exitSpy = vi.spyOn(process, "exit").mockImplementation(((code?: string | number | null) => {
				events.push(`exit:${code}`);
				throw new Error(`MOCK_EXIT:${code}`);
			}) as typeof process.exit);

			const shutdownPromise = internals.shutdown(143, false).catch((error) => error);
			await vi.advanceTimersByTimeAsync(0);

			// While waiting on server.close() grace period, signal handlers are STILL registered.
			expect(signalCleanup).not.toHaveBeenCalled();
			expect(clientSocket.end).toHaveBeenCalledOnce();
			expect(serverClose).toHaveBeenCalledOnce();

			await vi.advanceTimersByTimeAsync(300);
			const result = await shutdownPromise;
			expect(result).toBeInstanceOf(Error);
			expect((result as Error).message).toBe("MOCK_EXIT:143");
			expect(clientSocket.destroy).toHaveBeenCalledOnce();
			expect(cleanupSocketSpy).toHaveBeenCalledOnce();
			expect(existsSync(cacheRoot)).toBe(false);
			expect(leaseRelease).toHaveBeenCalledOnce();
			expect(ownershipRelease).toHaveBeenCalledOnce();
			expect(signalCleanup).toHaveBeenCalledOnce();
			expect(exitSpy).toHaveBeenCalledWith(143);

			// Signal handler teardown happened AFTER socket/lease/ownership cleanup.
			expect(events.indexOf("socket.destroy")).toBeLessThan(events.indexOf("cleanupSocket"));
			expect(events.indexOf("cleanupSocket")).toBeLessThan(events.indexOf("signal.cleanup"));
			expect(events.indexOf("ownership.release")).toBeLessThan(events.indexOf("signal.cleanup"));
		});

		it("completes shutdown over a real IPC socket even when a connected peer holds its socket half-open", async () => {
			const root = createTempDir("prime-b2f-real-sock-");
			const socketPath =
				process.platform === "win32"
					? `\\\\.\\pipe\\prime-b2f-real-sock-${randomUUID().slice(0, 8)}`
					: join(root, "sup.sock");
			const accepted = createDeferred<Socket>();
			const server = createServer((socket) => accepted.resolve(socket));
			openServers.push(server);
			await new Promise<void>((resolveListen) => server.listen(socketPath, resolveListen));

			// Peer uses allowHalfOpen: true so server.end() never closes the client write half.
			const peer = createConnection({ path: socketPath, allowHalfOpen: true });
			openSockets.push(peer);
			await new Promise<void>((resolveConnect) => peer.once("connect", resolveConnect));
			const serverSideSocket = await accepted.promise;
			openSockets.push(serverSideSocket);

			const supervisor = new DaemonSupervisor(socketPath, {
				defaultSessionConfig: { agentDir: root, cwd: root },
				descriptorDir: join(root, "workers"),
			});
			const leaseRelease = vi.fn(async () => undefined);
			const ownershipRelease = vi.fn(async () => undefined);
			const internals = supervisor as unknown as {
				clients: Set<{ id: string; socket: Socket; detachInput(): void }>;
				server: Server;
				catalog: { stop: ReturnType<typeof vi.fn> };
				socketLease: { release: typeof leaseRelease };
				ownership: { release: typeof ownershipRelease };
				log: ReturnType<typeof vi.fn>;
				shutdown(exitCode: number, stopWorkers: boolean): Promise<never>;
			};
			internals.server = server;
			internals.catalog = { stop: vi.fn(async () => undefined) };
			internals.socketLease = { release: leaseRelease };
			internals.ownership = { release: ownershipRelease };
			internals.log = vi.fn();
			internals.clients.add({ id: "half-open-peer", socket: serverSideSocket, detachInput: () => undefined });

			vi.spyOn(process, "exit").mockImplementation(((code?: string | number | null) => {
				throw new Error(`MOCK_EXIT:${code}`);
			}) as typeof process.exit);

			const startedAt = Date.now();
			await expect(internals.shutdown(0, false)).rejects.toThrow("MOCK_EXIT:0");
			expect(Date.now() - startedAt).toBeLessThan(3_000);
			expect(serverSideSocket.destroyed).toBe(true);
			expect(leaseRelease).toHaveBeenCalledOnce();
			expect(ownershipRelease).toHaveBeenCalledOnce();
		});

		it("destroys late incoming connections during shutdown and still exits on re-entrant shutdown if cleanupSocket throws", async () => {
			const root = createTempDir("prime-b2f-late-conn-");
			const supervisor = new DaemonSupervisor(join(root, "sup.sock"), {
				defaultSessionConfig: { agentDir: root, cwd: root },
				descriptorDir: join(root, "workers"),
			});
			const signalCleanup = vi.fn();
			const internals = supervisor as unknown as {
				shuttingDown: boolean;
				clients: Set<unknown>;
				signalCleanupHandlers: Array<() => void>;
				cleanupSocket: ReturnType<typeof vi.fn>;
				log: ReturnType<typeof vi.fn>;
				handleConnection(socket: Socket): void;
				shutdown(exitCode: number, stopWorkers: boolean): Promise<never>;
			};
			internals.shuttingDown = true;
			internals.signalCleanupHandlers.push(signalCleanup);
			internals.cleanupSocket = vi.fn(() => {
				throw new Error("unlink EBUSY");
			});
			internals.log = vi.fn();

			const lateSocket = Object.assign(new EventEmitter(), {
				destroyed: false,
				destroy: vi.fn(),
				write: vi.fn(),
			}) as unknown as Socket & { destroy: ReturnType<typeof vi.fn>; write: ReturnType<typeof vi.fn> };

			internals.handleConnection(lateSocket);
			expect(lateSocket.destroy).toHaveBeenCalledOnce();
			expect(lateSocket.write).not.toHaveBeenCalled();
			expect(internals.clients.size).toBe(0);

			vi.spyOn(process, "exit").mockImplementation(((code?: string | number | null) => {
				throw new Error(`MOCK_EXIT:${code}`);
			}) as typeof process.exit);

			await expect(internals.shutdown(143, false)).rejects.toThrow("MOCK_EXIT:143");
			expect(signalCleanup).toHaveBeenCalledOnce();
		});
	});

	describe("Bug 2: DaemonWorkerClient.requestWire() avoids unhandled rejections while channel.send() is pending", () => {
		it("does not emit unhandledRejection when a request times out or closes during backpressured send()", async () => {
			vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
			const flushTurn = () => new Promise<void>((resolveTick) => setImmediate(resolveTick));
			const unhandled: unknown[] = [];
			const onUnhandled = (reason: unknown) => {
				unhandled.push(reason);
			};
			process.on("unhandledRejection", onUnhandled);
			const makeBackpressuredClient = () => {
				const sendDeferred = createDeferred<void>();
				const client = new DaemonWorkerClient("/tmp/unused-worker.sock");
				const internals = client as unknown as {
					socket: { destroyed: boolean; destroy: ReturnType<typeof vi.fn> };
					channel: { send: ReturnType<typeof vi.fn>; close: ReturnType<typeof vi.fn> };
				};
				internals.socket = { destroyed: false, destroy: vi.fn() };
				internals.channel = {
					send: vi.fn(() => sendDeferred.promise),
					close: vi.fn(),
				};
				return { client, sendDeferred };
			};
			try {
				// Case 1: Timeout fires before send() resolves.
				{
					const { client, sendDeferred } = makeBackpressuredClient();
					const requestResult = client.request({ type: "list" }, 25).catch((error) => error);
					await vi.advanceTimersByTimeAsync(30);
					expect(await requestResult).toBeInstanceOf(DaemonWorkerProbeTimeoutError);
					// Rejecting the stalled send afterwards must not emit unhandledRejection.
					sendDeferred.reject(new Error("late write failure after timeout"));
					await flushTurn();
				}

				// Case 2: client.close() runs while send() is still suspended.
				{
					const { client, sendDeferred } = makeBackpressuredClient();
					const requestResult = client.request({ type: "list" }, 5_000).catch((error) => error);
					await flushTurn();
					client.close();
					const error = await requestResult;
					expect(error).toBeInstanceOf(Error);
					expect((error as Error).message).toBe("Daemon worker client closed");
					sendDeferred.reject(new Error("write failed after close"));
					await flushTurn();
				}

				// Case 3: send() rejects directly before timeout.
				{
					const { client, sendDeferred } = makeBackpressuredClient();
					const requestResult = client.request({ type: "list" }, 5_000).catch((error) => error);
					await flushTurn();
					sendDeferred.reject(new Error("EPIPE"));
					const error = await requestResult;
					expect(error).toBeInstanceOf(Error);
					expect((error as Error).message).toBe("EPIPE");
					await flushTurn();
				}

				expect(unhandled).toEqual([]);
			} finally {
				process.off("unhandledRejection", onUnhandled);
			}
		});
	});

	describe("Bug 3: tryReuseOrReclaimWorkerForCreate() preserves live clients and never force-kills IPC-responsive workers", () => {
		function makeWorkerFixture() {
			return {
				descriptor: {
					workerId: "worker-live",
					pid: process.pid,
					processStartId: "ps:live-1",
					rootActiveSessionId: "active-root",
					sessionFile: "/tmp/live-session.jsonl",
					lifecycle: "recovering" as string,
					consecutiveFailures: 0,
					lastError: undefined as string | undefined,
				},
				client: undefined as { close: ReturnType<typeof vi.fn> } | undefined,
				summaries: new Map(),
				intentionalStop: false,
				deferredRecoveryRounds: 0,
			};
		}

		it("does not clobber a concurrently adopted client or force-kill the worker when probe subscribe fails", async () => {
			const worker = makeWorkerFixture();
			const probedClient = { close: vi.fn() };
			const adoptedClient = { close: vi.fn() };
			const stopWorker = vi.fn(async () => undefined);
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map([[worker.descriptor.workerId, worker]]),
				shuttingDown: false,
				processIdentity: vi.fn(() => "current"),
				reuseWorkerForCreate: vi.fn(async () => {
					throw new Error("worker recovering");
				}),
				connectWorker: vi.fn(async (target: typeof worker) => {
					target.client = probedClient;
					return probedClient;
				}),
				subscribeWorker: vi.fn(async (target: typeof worker) => {
					// Simulate concurrent adoptOrRecoverWorker replacing probedClient with adoptedClient.
					probedClient.close();
					target.client = adoptedClient;
					throw new Error("Daemon worker client closed");
				}),
				stopWorker,
				log: vi.fn(),
			}) as {
				tryReuseOrReclaimWorkerForCreate(
					w: typeof worker,
					ownerClientId: string | undefined,
					sessionPath: string,
				): Promise<unknown>;
			};

			await expect(
				supervisor.tryReuseOrReclaimWorkerForCreate(worker, undefined, "/tmp/live-session.jsonl"),
			).rejects.toThrow("Daemon worker client closed");

			expect(worker.client).toBe(adoptedClient);
			expect(adoptedClient.close).not.toHaveBeenCalled();
			expect(stopWorker).not.toHaveBeenCalled();
		});

		it("does not force-kill a worker that answered IPC connectWorker() when subscribeWorker() fails transiently", async () => {
			const worker = makeWorkerFixture();
			const probedClient = { close: vi.fn() };
			const stopWorker = vi.fn(async () => undefined);
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map([[worker.descriptor.workerId, worker]]),
				shuttingDown: false,
				processIdentity: vi.fn(() => "current"),
				reuseWorkerForCreate: vi.fn(async () => {
					throw new Error("worker recovering");
				}),
				connectWorker: vi.fn(async (target: typeof worker) => {
					target.client = probedClient;
					return probedClient;
				}),
				subscribeWorker: vi.fn(async () => {
					throw new Error("transient subscribe error");
				}),
				stopWorker,
				log: vi.fn(),
			}) as {
				tryReuseOrReclaimWorkerForCreate(
					w: typeof worker,
					ownerClientId: string | undefined,
					sessionPath: string,
				): Promise<unknown>;
			};

			await expect(
				supervisor.tryReuseOrReclaimWorkerForCreate(worker, undefined, "/tmp/live-session.jsonl"),
			).rejects.toThrow("transient subscribe error");

			expect(probedClient.close).toHaveBeenCalledOnce();
			expect(worker.client).toBeUndefined();
			expect(stopWorker).not.toHaveBeenCalled();
		});

		it("does not fall through to stopWorker() when connect+subscribe+refresh succeed but isWorkerReadyForCreate() is false", async () => {
			const worker = makeWorkerFixture();
			const probedClient = { close: vi.fn() };
			const stopWorker = vi.fn(async () => undefined);
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map([[worker.descriptor.workerId, worker]]),
				shuttingDown: false,
				processIdentity: vi.fn(() => "current"),
				reuseWorkerForCreate: vi.fn(async () => {
					throw new Error("assigned root session is missing");
				}),
				connectWorker: vi.fn(async (target: typeof worker) => {
					target.client = probedClient;
					return probedClient;
				}),
				subscribeWorker: vi.fn(async () => undefined),
				refreshWorkerSummaries: vi.fn(async () => undefined),
				persistWorker: vi.fn(),
				onWorkerResidencyGained: vi.fn(),
				isWorkerReadyForCreate: vi.fn(() => false),
				stopWorker,
				log: vi.fn(),
			}) as {
				tryReuseOrReclaimWorkerForCreate(
					w: typeof worker,
					ownerClientId: string | undefined,
					sessionPath: string,
				): Promise<unknown>;
			};

			await expect(
				supervisor.tryReuseOrReclaimWorkerForCreate(worker, undefined, "/tmp/live-session.jsonl"),
			).rejects.toThrow("assigned root session is missing");

			expect(worker.client).toBe(probedClient);
			expect(probedClient.close).not.toHaveBeenCalled();
			expect(stopWorker).not.toHaveBeenCalled();
		});

		it("does not clobber a concurrently adopted client when connectWorker() fails", async () => {
			const worker = makeWorkerFixture();
			const adoptedClient = { close: vi.fn() };
			const stopWorker = vi.fn(async () => undefined);
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map([[worker.descriptor.workerId, worker]]),
				shuttingDown: false,
				processIdentity: vi.fn(() => "current"),
				reuseWorkerForCreate: vi.fn(async () => {
					throw new Error("worker recovering");
				}),
				connectWorker: vi.fn(async (target: typeof worker) => {
					// Concurrent adoption finishes installing its client while our probe fails.
					target.client = adoptedClient;
					throw new DaemonWorkerProbeTimeoutError("probe timed out");
				}),
				stopWorker,
				log: vi.fn(),
			}) as {
				tryReuseOrReclaimWorkerForCreate(
					w: typeof worker,
					ownerClientId: string | undefined,
					sessionPath: string,
				): Promise<unknown>;
			};

			await expect(
				supervisor.tryReuseOrReclaimWorkerForCreate(worker, undefined, "/tmp/live-session.jsonl"),
			).rejects.toBeInstanceOf(DaemonWorkerProbeTimeoutError);

			expect(worker.client).toBe(adoptedClient);
			expect(stopWorker).not.toHaveBeenCalled();
		});
	});

	describe("Bug 4: createOrReuseWorker() re-checks openingWorkers after every reclaim await (no split-brain)", () => {
		it("joins a concurrent opener registered during a second reclaim instead of launching a duplicate worker", async () => {
			const root = createTempDir("prime-b2f-splitbrain-");
			const sessionPath = join(root, "shared.jsonl");
			writeFileSync(sessionPath, "");

			const w1 = {
				descriptor: {
					workerId: "w1",
					pid: 1001,
					rootActiveSessionId: "a1",
					sessionFile: sessionPath,
					lifecycle: "failed",
					createCommand: { type: "create" as const, sessionPath },
				},
				client: undefined,
				summaries: new Map(),
			};
			const w2 = {
				descriptor: {
					workerId: "w2",
					pid: 1002,
					rootActiveSessionId: "a2",
					sessionFile: sessionPath,
					lifecycle: "failed",
					createCommand: { type: "create" as const, sessionPath },
				},
				client: undefined,
				summaries: new Map(),
			};
			const w3 = {
				descriptor: {
					workerId: "w3",
					pid: 1003,
					rootActiveSessionId: "a3",
					sessionFile: sessionPath,
					lifecycle: "ready",
					createCommand: { type: "create" as const, sessionPath },
				},
				client: {},
				summaries: new Map(),
			};

			const workers = new Map<
				string,
				{ descriptor: typeof w1.descriptor; client: object | undefined; summaries: Map<unknown, unknown> }
			>([["w1", w1]]);
			const w1ReclaimEntered = createDeferred<void>();
			const releaseW1Reclaim = createDeferred<void>();
			const w2ReclaimEntered = createDeferred<void>();
			const releaseW2Reclaim = createDeferred<void>();
			const launchW3Entered = createDeferred<void>();
			const releaseW3Launch = createDeferred<void>();

			const launchWorker = vi.fn(async () => {
				launchW3Entered.resolve();
				await releaseW3Launch.promise;
				workers.set("w3", w3);
				return w3;
			});

			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers,
				openingWorkers: new Map(),
				catalogOpeningWorkers: new Map(),
				defaultSessionConfig: { agentDir: root, cwd: root },
				shuttingDown: false,
				matchWorkers: vi.fn(() => []),
				reclaimStaleWorkerRegistration: vi.fn(async (target: typeof w1) => {
					if (target.descriptor.workerId === "w1") {
						w1ReclaimEntered.resolve();
						await releaseW1Reclaim.promise;
						workers.delete("w1");
						// While Request A was reclaiming W1, W2 appeared and died.
						workers.set("w2", w2);
						return true;
					}
					if (target.descriptor.workerId === "w2") {
						w2ReclaimEntered.resolve();
						// Remove W2 so Request C sees neither worker nor openingWorkers and starts launching W3.
						workers.delete("w2");
						await releaseW2Reclaim.promise;
						return true;
					}
					return false;
				}),
				launchWorker,
				log: vi.fn(),
			}) as {
				createOrReuseWorker(clientId: string, command: { type: "create"; sessionPath: string }): Promise<typeof w3>;
			};

			const reqA = supervisor.createOrReuseWorker("client-a", { type: "create", sessionPath });
			await w1ReclaimEntered.promise;
			releaseW1Reclaim.resolve();
			await w2ReclaimEntered.promise;

			// Request C arrives while Request A is still suspended reclaiming W2.
			const reqC = supervisor.createOrReuseWorker("client-c", { type: "create", sessionPath });
			await launchW3Entered.promise;

			// Now Request A's W2 reclaim finishes; it MUST loop back and join Request C's openingWorkers entry.
			releaseW2Reclaim.resolve();
			await Promise.resolve();
			await Promise.resolve();
			releaseW3Launch.resolve();

			const [resA, resC] = await Promise.all([reqA, reqC]);
			expect(resA).toBe(w3);
			expect(resC).toBe(w3);
			expect(launchWorker).toHaveBeenCalledTimes(1);
		});
	});

	describe("Bug 5: SupervisorLink.ensureConnectedInternal() never installs a torn-down client", () => {
		it("rejects and reconnects cleanly when teardown() races after waitForHello() resolves", async () => {
			const clients: Array<{ closeCount: number; requests: DaemonCommandBody[]; fireClose?: () => void }> = [];
			const helloDeferred = createDeferred<unknown>();

			const link = new SupervisorLink({
				socketPath: "/tmp/unused-sup.sock",
				factory: () => {
					const index = clients.length;
					const state = {
						closeCount: 0,
						requests: [] as DaemonCommandBody[],
						fireClose: undefined as (() => void) | undefined,
					};
					clients.push(state);
					const mock: DaemonClientLike = {
						connect: async () => undefined,
						waitForHello: () => (index === 0 ? helloDeferred.promise : Promise.resolve({})),
						onClose(listener) {
							state.fireClose = listener;
							return () => {
								state.fireClose = undefined;
							};
						},
						close() {
							state.closeCount += 1;
						},
						async request(command): Promise<DaemonResponse> {
							state.requests.push(command);
							if (state.closeCount > 0) {
								throw new Error("used closed client");
							}
							return { id: "r", type: "response", command: command.type, success: true, data: { ok: true } };
						},
					};
					return mock;
				},
			});

			const firstConnect = link.ensureConnected();
			await Promise.resolve();

			// Resolve hello AND trigger teardown synchronously in the same turn before continuation resumes.
			helloDeferred.resolve({});
			clients[0]!.fireClose?.();

			await expect(firstConnect).rejects.toThrow("Supervisor link was closed during handshake");
			expect(clients[0]!.closeCount).toBeGreaterThan(0);

			// Subsequent request must establish a fresh client instead of reusing the closed first client.
			const response = await link.request({ type: "list_agent_peers" } as DaemonCommandBody);
			expect(response.success).toBe(true);
			expect(clients).toHaveLength(2);
			expect(clients[0]!.requests).toHaveLength(0);
			expect(clients[1]!.requests).toHaveLength(1);
			link.close();
		});

		it("aborts immediately after connect() without calling waitForHello() if teardown() ran during connect()", async () => {
			const connectDeferred = createDeferred<void>();
			const waitForHello = vi.fn(async () => ({}));
			const closeFn = vi.fn();

			const link = new SupervisorLink({
				socketPath: "/tmp/unused-sup.sock",
				factory: () => ({
					connect: () => connectDeferred.promise,
					waitForHello,
					onClose: () => () => undefined,
					close: closeFn,
					request: vi.fn(),
				}),
			});

			const pending = link.ensureConnected();
			link.teardown();
			connectDeferred.resolve();

			await expect(pending).rejects.toThrow("Supervisor link was closed during handshake");
			expect(waitForHello).not.toHaveBeenCalled();
			expect(closeFn).toHaveBeenCalled();
			link.close();
		});

		it("does not tear down a replacement client when an older client's request rejects with DaemonSocketClosedError", async () => {
			const firstRequest = createDeferred<DaemonResponse>();
			const clients: Array<{ close: ReturnType<typeof vi.fn>; request: ReturnType<typeof vi.fn> }> = [];
			const link = new SupervisorLink({
				socketPath: "/tmp/unused-sup.sock",
				factory: () => {
					const idx = clients.length;
					const close = vi.fn();
					const request = vi.fn(async (cmd: DaemonCommandBody): Promise<DaemonResponse> => {
						if (idx === 0) return firstRequest.promise;
						return { id: "r2", type: "response", command: cmd.type, success: true, data: { ok: true } };
					});
					clients.push({ close, request });
					return {
						connect: async () => undefined,
						waitForHello: async () => ({}),
						onClose: () => () => undefined,
						close,
						request,
					};
				},
			});

			const inflight = link.request({ type: "list_agent_peers" } as DaemonCommandBody);
			await new Promise((resolveTick) => setImmediate(resolveTick));
			// Teardown old client and establish healthy replacement client.
			link.teardown();
			const second = await link.request({ type: "list_agent_peers" } as DaemonCommandBody);
			expect(second.success).toBe(true);
			expect(clients).toHaveLength(2);
			expect(clients[1]!.close).not.toHaveBeenCalled();

			// Stale client's request finally rejects with DaemonSocketClosedError -> must not tear down client #2.
			firstRequest.reject(new DaemonSocketClosedError("/tmp/unused-sup.sock", "shutdown"));
			await expect(inflight).rejects.toBeInstanceOf(DaemonSocketClosedError);
			expect(clients[1]!.close).not.toHaveBeenCalled();

			// Next request still reuses client #2 without reconnecting.
			await link.request({ type: "list_agent_peers" } as DaemonCommandBody);
			expect(clients).toHaveLength(2);
			link.close();
		});
	});

	describe("Bug 6: adoptOrRecoverWorker() propagates supervisor_generation_stale and closes leaked worker clients", () => {
		it("rethrows supervisor_generation_stale after connectWorker() and closes the connected worker client", async () => {
			const workerClient = { close: vi.fn() };
			const staleError = Object.assign(new Error("generation superseded"), {
				code: "supervisor_generation_stale" as const,
			});
			const worker = {
				descriptor: {
					workerId: "worker-adopt-stale",
					pid: process.pid,
					processStartId: "ps:adopt-1",
					rootActiveSessionId: "active-adopt",
					lifecycle: "recovering",
					consecutiveFailures: 0,
				},
				client: undefined as typeof workerClient | undefined,
				deferredRecoveryRounds: 0,
			};
			let assertCalls = 0;
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map([[worker.descriptor.workerId, worker]]),
				processIdentity: vi.fn(() => "current"),
				assertRecoveryAllowed: vi.fn(async () => {
					assertCalls += 1;
					if (assertCalls >= 2) {
						throw staleError;
					}
				}),
				connectWorker: vi.fn(async (target: typeof worker) => {
					target.client = workerClient;
					return workerClient;
				}),
				subscribeWorker: vi.fn(async () => undefined),
				refreshWorkerSummaries: vi.fn(async () => undefined),
				persistWorker: vi.fn(),
				onWorkerResidencyGained: vi.fn(),
				recoverWorker: vi.fn(),
				log: vi.fn(),
			}) as {
				adoptOrRecoverWorker(target: typeof worker): Promise<void>;
			};

			await expect(supervisor.adoptOrRecoverWorker(worker)).rejects.toBe(staleError);
			expect(workerClient.close).toHaveBeenCalledOnce();
			expect(worker.client).toBeUndefined();
			expect(
				(supervisor as unknown as { recoverWorker: ReturnType<typeof vi.fn> }).recoverWorker,
			).not.toHaveBeenCalled();
		});

		it("still suppresses supervisor_recovery_cancelled (shutdown admission) while closing any newly connected worker client", async () => {
			const workerClient = { close: vi.fn() };
			const shutdownError = Object.assign(new Error("shutdown admission active"), {
				code: "supervisor_recovery_cancelled" as const,
			});
			const worker = {
				descriptor: {
					workerId: "worker-adopt-shutdown",
					pid: process.pid,
					processStartId: "ps:adopt-2",
					rootActiveSessionId: "active-adopt-2",
					lifecycle: "recovering",
					consecutiveFailures: 0,
				},
				client: undefined as typeof workerClient | undefined,
				deferredRecoveryRounds: 0,
			};
			let assertCalls = 0;
			const recoverWorker = vi.fn();
			const log = vi.fn();
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map([[worker.descriptor.workerId, worker]]),
				processIdentity: vi.fn(() => "current"),
				assertRecoveryAllowed: vi.fn(async () => {
					assertCalls += 1;
					if (assertCalls >= 2) {
						throw shutdownError;
					}
				}),
				connectWorker: vi.fn(async (target: typeof worker) => {
					target.client = workerClient;
					return workerClient;
				}),
				subscribeWorker: vi.fn(async () => undefined),
				refreshWorkerSummaries: vi.fn(async () => undefined),
				recoverWorker,
				log,
			}) as {
				adoptOrRecoverWorker(target: typeof worker): Promise<void>;
			};

			await expect(supervisor.adoptOrRecoverWorker(worker)).resolves.toBeUndefined();
			expect(workerClient.close).toHaveBeenCalledOnce();
			expect(worker.client).toBeUndefined();
			expect(recoverWorker).not.toHaveBeenCalled();
			expect(log).not.toHaveBeenCalled();
		});

		it("rethrows supervisor_generation_stale and closes connected client on stopRequestedAt adoption path", async () => {
			const workerClient = { close: vi.fn() };
			const staleError = Object.assign(new Error("generation superseded during stop"), {
				code: "supervisor_generation_stale" as const,
			});
			const worker = {
				descriptor: {
					workerId: "worker-adopt-stop-stale",
					pid: process.pid,
					processStartId: undefined as string | undefined,
					rootActiveSessionId: "active-stop-adopt",
					lifecycle: "recovering",
					stopRequestedAt: new Date().toISOString(),
				},
				client: undefined as typeof workerClient | undefined,
			};
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map([[worker.descriptor.workerId, worker]]),
				assertRecoveryAllowed: vi.fn(async () => undefined),
				connectWorker: vi.fn(async (target: typeof worker) => {
					target.client = workerClient;
					return workerClient;
				}),
				persistWorker: vi.fn(),
				stopWorker: vi.fn(async () => {
					throw staleError;
				}),
				log: vi.fn(),
			}) as {
				adoptOrRecoverWorker(target: typeof worker): Promise<void>;
			};

			await expect(supervisor.adoptOrRecoverWorker(worker)).rejects.toBe(staleError);
			expect(workerClient.close).toHaveBeenCalledOnce();
			expect(worker.client).toBeUndefined();
		});
	});

	describe("Bug 7: flushRosterUpdates() deduplicates per client so newly subscribed/resynced clients never strand", () => {
		function makeRosterSupervisor() {
			const writesByClient = new Map<object, Array<Extract<DaemonOutbound, { type: "roster_update" }>>>();
			const write = vi.fn((client: object, message: DaemonOutbound) => {
				if (message.type === "roster_update") {
					let list = writesByClient.get(client);
					if (!list) {
						list = [];
						writesByClient.set(client, list);
					}
					list.push(message);
				}
				return true;
			});
			const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
				workers: new Map(),
				clients: new Set<object>(),
				pendingRosterChanged: new Set<string>(),
				pendingRosterRemoved: new Set<string>(),
				rosterPushScheduled: true, // Manual flushes for determinism.
				write,
				log: vi.fn(),
			}) as {
				clients: Set<{
					id: string;
					rosterSubscribed?: boolean;
					backpressured?: boolean;
					rosterResyncPending?: boolean;
				}>;
				writeRosterEntry(entry: ReturnType<typeof workerRosterEntryFromSummary>): AgentRosterEntry;
				flushRosterUpdates(): void;
				rosterEntriesForClient(client?: object): AgentRosterEntry[];
				roster(): { delete(agentId: string): void };
			};
			return { supervisor, writesByClient };
		}

		it("delivers S2 -> S1 revert to a client that subscribed during S2 without resending S1 to an older subscriber", () => {
			const { supervisor, writesByClient } = makeRosterSupervisor();
			const clientA = { id: "a", rosterSubscribed: true, backpressured: false };
			const clientB = { id: "b", rosterSubscribed: true, backpressured: false };
			supervisor.clients.add(clientA);

			// Initial state S1 (idle) flushed to Client A.
			const row = (busy: boolean) =>
				workerRosterEntryFromSummary(
					makeSummary({
						id: "agent-1",
						sessionId: "agent-1",
						isSessionActive: busy,
						activity: busy ? "working" : "idle",
					}),
				);
			supervisor.writeRosterEntry(row(false));
			supervisor.flushRosterUpdates();
			expect(writesByClient.get(clientA)).toHaveLength(1);
			writesByClient.get(clientA)!.length = 0;

			// Transition S1 -> S2 before flush.
			supervisor.writeRosterEntry(row(true));
			// Client B subscribes mid-window and receives S2 in its snapshot.
			supervisor.clients.add(clientB);
			const snapshotB = supervisor.rosterEntriesForClient(clientB);
			expect(snapshotB[0]?.summary.isSessionActive).toBe(true);

			// Agent transitions back S2 -> S1 before flush runs.
			supervisor.writeRosterEntry(row(false));
			supervisor.flushRosterUpdates();

			// Client B MUST receive S1 so it is not permanently stranded on S2.
			expect(writesByClient.get(clientB)).toHaveLength(1);
			expect(writesByClient.get(clientB)![0]!.changed[0]?.summary.isSessionActive).toBe(false);
			// Client A already had S1 and does not receive a redundant push.
			expect(writesByClient.get(clientA)).toHaveLength(0);
		});

		it("still delivers S1 -> S2 to older Client A when Client B subscribes during S2 and no revert happens", () => {
			const { supervisor, writesByClient } = makeRosterSupervisor();
			const clientA = { id: "a", rosterSubscribed: true, backpressured: false };
			const clientB = { id: "b", rosterSubscribed: true, backpressured: false };
			supervisor.clients.add(clientA);

			const row = (busy: boolean) =>
				workerRosterEntryFromSummary(
					makeSummary({
						id: "agent-1",
						sessionId: "agent-1",
						isSessionActive: busy,
						activity: busy ? "working" : "idle",
					}),
				);
			supervisor.writeRosterEntry(row(false));
			supervisor.flushRosterUpdates();
			writesByClient.get(clientA)!.length = 0;

			supervisor.writeRosterEntry(row(true));
			supervisor.clients.add(clientB);
			const snapshotB = supervisor.rosterEntriesForClient(clientB);
			expect(snapshotB[0]?.summary.isSessionActive).toBe(true);

			supervisor.flushRosterUpdates();

			expect(writesByClient.get(clientA)).toHaveLength(1);
			expect(writesByClient.get(clientA)![0]!.changed[0]?.summary.isSessionActive).toBe(true);
			expect(writesByClient.get(clientB) ?? []).toHaveLength(0);
		});

		it("delivers re-added row to a client that subscribed during the transient delete window", () => {
			const { supervisor, writesByClient } = makeRosterSupervisor();
			const clientA = { id: "a", rosterSubscribed: true, backpressured: false };
			const clientB = { id: "b", rosterSubscribed: true, backpressured: false };
			supervisor.clients.add(clientA);

			const row = workerRosterEntryFromSummary(makeSummary({ id: "agent-1", sessionId: "agent-1" }));
			supervisor.writeRosterEntry(row);
			supervisor.flushRosterUpdates();
			writesByClient.get(clientA)!.length = 0;

			supervisor.roster().delete("agent-1");
			supervisor.clients.add(clientB);
			expect(supervisor.rosterEntriesForClient(clientB)).toEqual([]);

			supervisor.writeRosterEntry(row);
			supervisor.flushRosterUpdates();

			expect(writesByClient.get(clientB)).toHaveLength(1);
			expect(writesByClient.get(clientB)![0]!.changed[0]?.agentId).toBe("agent-1");
			expect(writesByClient.get(clientA)).toHaveLength(0);
		});

		it("delivers S2 -> S1 revert after a backpressured client recovers via drain resync", () => {
			const { supervisor, writesByClient } = makeRosterSupervisor();
			const internals = supervisor as unknown as {
				handleConnection(socket: unknown): void;
				connectionIds: Map<string, number>;
				sessionInputPauseEpochs: Map<string, number>;
				detachingInputPauseSessions: Map<string, Set<string>>;
				ready: Promise<void>;
				catchUpClient: ReturnType<typeof vi.fn>;
			};
			internals.connectionIds = new Map();
			internals.sessionInputPauseEpochs = new Map();
			internals.detachingInputPauseSessions = new Map();
			internals.ready = new Promise(() => undefined);
			internals.catchUpClient = vi.fn(async () => undefined);

			const clientA = { id: "a", rosterSubscribed: true, backpressured: false };
			supervisor.clients.add(clientA);
			const socketC = Object.assign(new EventEmitter(), { destroyed: false, write: () => true });
			internals.handleConnection(socketC);
			const clientC = [...supervisor.clients].find((c) => c !== clientA)!;
			clientC.rosterSubscribed = true;
			clientC.backpressured = true;

			const row = (busy: boolean) =>
				workerRosterEntryFromSummary(
					makeSummary({
						id: "agent-1",
						sessionId: "agent-1",
						isSessionActive: busy,
						activity: busy ? "working" : "idle",
					}),
				);
			supervisor.writeRosterEntry(row(false));
			supervisor.flushRosterUpdates();
			expect(clientC.rosterResyncPending).toBe(true);

			// Transition S1 -> S2 before flush, then Client C drains and receives S2 in its resync snapshot.
			supervisor.writeRosterEntry(row(true));
			socketC.emit("drain");
			const resyncMsg = writesByClient.get(clientC)?.find((m) => m.resync === true);
			expect(resyncMsg?.changed[0]?.summary.isSessionActive).toBe(true);
			writesByClient.get(clientC)!.length = 0;

			// Revert S2 -> S1 before flush runs; Client C must get S1 so it does not stay stuck on S2.
			supervisor.writeRosterEntry(row(false));
			supervisor.flushRosterUpdates();
			expect(writesByClient.get(clientC)).toHaveLength(1);
			expect(writesByClient.get(clientC)![0]!.changed[0]?.summary.isSessionActive).toBe(false);
		});
	});

	describe("Bug 8: acquireDaemonShutdownAdmission() supports bounded timeouts and AbortSignal", () => {
		it("rejects with DaemonShutdownAdmissionError when timeoutMs elapses while another holder is active", async () => {
			const registryDir = createTempDir("prime-b2f-admission-timeout-");
			process.env[REGISTRY_DIR_ENV] = registryDir;

			const first = await acquireDaemonShutdownAdmission();
			try {
				const startedAt = Date.now();
				await expect(acquireDaemonShutdownAdmission({ timeoutMs: 120 })).rejects.toSatisfy((error: unknown) => {
					return (
						error instanceof DaemonShutdownAdmissionError &&
						error.code === "daemon_shutdown_in_progress" &&
						error.message.includes(`pid ${process.pid}`)
					);
				});
				expect(Date.now() - startedAt).toBeLessThan(2_000);
			} finally {
				await first.release();
			}
		});

		it("cancels promptly when AbortSignal fires and does not acquire when already aborted", async () => {
			const registryDir = createTempDir("prime-b2f-admission-abort-");
			process.env[REGISTRY_DIR_ENV] = registryDir;

			const alreadyAborted = new AbortController();
			alreadyAborted.abort(new Error("pre-aborted"));
			await expect(acquireDaemonShutdownAdmission({ signal: alreadyAborted.signal })).rejects.toThrow("pre-aborted");
			expect(existsSync(join(registryDir, "shutdown-admission.json"))).toBe(false);

			const first = await acquireDaemonShutdownAdmission();
			try {
				const controller = new AbortController();
				const startedAt = Date.now();
				const pending = acquireDaemonShutdownAdmission({ timeoutMs: 10_000, signal: controller.signal });
				setImmediate(() => controller.abort(new Error("user cancelled")));
				await expect(pending).rejects.toThrow("user cancelled");
				expect(Date.now() - startedAt).toBeLessThan(2_000);
			} finally {
				await first.release();
			}
		});
	});

	describe("Bug 9: WorkerRecoveryJournal evicts closed sessions, fsyncs compaction, and deduplicates with sessionId", () => {
		it("evicts closed sessions from memory and compacted disk state without leaking historical subagents", () => {
			const root = createTempDir("prime-b2f-journal-");
			const path = join(root, "worker.recovery.jsonl");
			const journal = new WorkerRecoveryJournal(path);

			journal.record({
				activeSessionId: "root-active",
				sessionId: "root-session",
				sessionFile: "/tmp/root.jsonl",
				busy: true,
				operation: "prompt_accepted",
			});

			for (let i = 0; i < 100; i++) {
				journal.record({
					activeSessionId: `child-${i}`,
					sessionId: `child-session-${i}`,
					busy: true,
					operation: "prompt_accepted",
				});
				journal.record({
					activeSessionId: `child-${i}`,
					sessionId: `child-session-${i}`,
					busy: false,
					operation: "closed:deleted",
				});
			}

			// Even before compaction (while root is still busy), closed children are evicted in memory and on replay.
			expect(journal.getLatest()).toHaveLength(1);
			expect(journal.getLatest()[0]?.activeSessionId).toBe("root-active");
			expect(WorkerRecoveryJournal.readLatest(path)).toHaveLength(1);
			expect(WorkerRecoveryJournal.readLatest(path)[0]?.activeSessionId).toBe("root-active");

			// Once root becomes idle, compaction rewrites ONLY the 1 live root session (not 101 lines).
			journal.record({
				activeSessionId: "root-active",
				sessionId: "root-session",
				sessionFile: "/tmp/root.jsonl",
				busy: false,
				operation: "turn_end",
			});
			const compactedLines = readFileSync(path, "utf8").trim().split("\n");
			expect(compactedLines).toHaveLength(1);
			expect(JSON.parse(compactedLines[0]!).activeSessionId).toBe("root-active");

			// Explicit delete() prunes an entry cleanly from memory and disk.
			expect(journal.delete("root-active")).toBe(true);
			expect(journal.delete("root-active")).toBe(false);
			expect(journal.getLatest()).toEqual([]);
			expect(WorkerRecoveryJournal.readLatest(path)).toEqual([]);
			expect(readFileSync(path, "utf8")).toBe("");
		});

		it("persists durable compaction with fsync, preserves sessionId updates, and ignores non-object JSON lines", () => {
			const root = createTempDir("prime-b2f-journal-durable-");
			const path = join(root, "worker.recovery.jsonl");
			const atomicSpy = vi.spyOn(atomicFileModule, "writeFileAtomicSync");

			const journal = new WorkerRecoveryJournal(path);
			journal.record({
				activeSessionId: "active-1",
				sessionId: "session-v1",
				sessionFile: "/tmp/s.jsonl",
				busy: false,
				operation: "ready",
			});
			expect(atomicSpy).toHaveBeenCalledWith(
				path,
				expect.stringContaining('"sessionId":"session-v1"'),
				expect.objectContaining({ mode: 0o600, fsync: true }),
			);

			// Changing only sessionId must NOT be dropped by record() deduplication.
			journal.record({
				activeSessionId: "active-1",
				sessionId: "session-v2",
				sessionFile: "/tmp/s.jsonl",
				busy: false,
				operation: "ready",
			});
			expect(journal.getLatest()[0]?.sessionId).toBe("session-v2");
			expect(WorkerRecoveryJournal.readLatest(path)[0]?.sessionId).toBe("session-v2");
			if (process.platform !== "win32") {
				expect(statSync(path).mode & 0o777).toBe(0o600);
			}

			// Corrupt non-object JSON lines (e.g. null, numbers, arrays) must not crash replay.
			writeFileSync(path, `${readFileSync(path, "utf8")}null\n[]\n123\n"str"\n{truncated\n`);
			expect(WorkerRecoveryJournal.readLatest(path)).toEqual([
				expect.objectContaining({ activeSessionId: "active-1", sessionId: "session-v2" }),
			]);

			// If atomic compaction fails, in-memory state rolls back to match disk.
			atomicSpy.mockImplementationOnce(() => {
				throw new Error("ENOSPC");
			});
			expect(() =>
				journal.record({
					activeSessionId: "active-1",
					sessionId: "session-v3",
					sessionFile: "/tmp/s.jsonl",
					busy: false,
					operation: "ready",
				}),
			).toThrow("ENOSPC");
			expect(journal.getLatest()[0]?.sessionId).toBe("session-v2");
		});
	});

	describe("Bug 10: dead worker retirement during create invalidates passive scheduled jobs and notifies heartbeats", () => {
		it("invokes broadcastHeartbeatsChanged() from tryReuseOrReclaimWorkerForCreate() and reclaimStaleWorkerRegistration()", async () => {
			for (const pathKind of ["tryReuse", "reclaimStale"] as const) {
				const worker = {
					descriptor: {
						workerId: `dead-${pathKind}`,
						pid: 999_999,
						processStartId: "ps:dead",
						rootActiveSessionId: `active-${pathKind}`,
						lifecycle: "failed" as const,
					},
					client: undefined,
					intentionalStop: false,
				};
				const broadcastHeartbeatsChanged = vi.fn();
				const supervisor = Object.assign(Object.create(DaemonSupervisor.prototype), {
					workers: new Map([[worker.descriptor.workerId, worker]]),
					shuttingDown: false,
					sessionInputPauses: new Map(),
					processIdentity: vi.fn(() => "gone"),
					reuseWorkerForCreate: vi.fn(async () => {
						throw new Error("worker failed");
					}),
					recoverUncertainWorkerOperations: vi.fn(async () => undefined),
					deleteWorkerDescriptor: vi.fn(),
					broadcastHeartbeatsChanged,
					log: vi.fn(),
				}) as {
					tryReuseOrReclaimWorkerForCreate(
						w: typeof worker,
						ownerClientId: string | undefined,
						sessionPath: string,
					): Promise<unknown>;
					reclaimStaleWorkerRegistration(w: typeof worker): Promise<boolean>;
				};

				if (pathKind === "tryReuse") {
					await expect(
						supervisor.tryReuseOrReclaimWorkerForCreate(worker, undefined, "/tmp/scheduled.jsonl"),
					).resolves.toBeUndefined();
				} else {
					await expect(supervisor.reclaimStaleWorkerRegistration(worker)).resolves.toBe(true);
				}

				expect(broadcastHeartbeatsChanged).toHaveBeenCalledOnce();
			}
		});

		it("invalidates passiveScheduledJobs and schedules wake recompute when retiring a dead worker on create", async () => {
			const root = createTempDir("prime-b2f-bug10-");
			const supervisor = new DaemonSupervisor(join(root, "sup.sock"), {
				defaultSessionConfig: { agentDir: root, cwd: root },
				descriptorDir: join(root, "workers"),
			});
			const worker = {
				descriptor: {
					workerId: "dead-scheduled",
					pid: 999_998,
					processStartId: "ps:dead-sched",
					rootActiveSessionId: "active-sched",
					lifecycle: "failed" as const,
				},
				client: undefined,
				intentionalStop: false,
			};
			const internals = supervisor as unknown as {
				workers: Map<string, typeof worker>;
				passiveScheduledJobs: { rows: unknown[]; scannedAt: number } | undefined;
				processIdentity: ReturnType<typeof vi.fn>;
				recoverUncertainWorkerOperations: ReturnType<typeof vi.fn>;
				deleteWorkerDescriptor: ReturnType<typeof vi.fn>;
				scheduleScheduledSessionWakeRecompute: ReturnType<typeof vi.fn>;
				reclaimStaleWorkerRegistration(target: typeof worker): Promise<boolean>;
				log: ReturnType<typeof vi.fn>;
			};
			internals.workers.set(worker.descriptor.workerId, worker);
			internals.passiveScheduledJobs = { rows: [], scannedAt: Date.now() };
			internals.processIdentity = vi.fn(() => "gone");
			internals.recoverUncertainWorkerOperations = vi.fn(async () => undefined);
			internals.deleteWorkerDescriptor = vi.fn();
			const wakeSpy = vi
				.spyOn(internals, "scheduleScheduledSessionWakeRecompute")
				.mockImplementation(() => undefined);
			internals.log = vi.fn();

			await expect(internals.reclaimStaleWorkerRegistration(worker)).resolves.toBe(true);
			expect(internals.passiveScheduledJobs).toBeUndefined();
			expect(wakeSpy).toHaveBeenCalledOnce();
		});
	});
});
