import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { AgentTool } from "@earendil-works/pi-agent-core";
import { Agent } from "@earendil-works/pi-agent-core";
import {
	createAssistantMessageEventStream,
	fauxAssistantMessage,
	fauxToolCall,
	registerFauxProvider,
} from "@earendil-works/pi-ai";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AgentSession, type AgentSessionEvent } from "../src/core/agent-session.js";
import {
	type CreateAgentSessionRuntimeFactory,
	createAgentSessionFromServices,
	createAgentSessionRuntime,
	createAgentSessionServices,
} from "../src/core/agent-session-runtime.js";
import { AuthStorage } from "../src/core/auth-storage.js";
import type { AgentCronJob } from "../src/core/cron-jobs.js";
import { convertToLlm } from "../src/core/messages.js";
import { ModelRegistry } from "../src/core/model-registry.js";
import type { ActionStore, SessionAction } from "../src/core/session-action-store.js";
import { SessionManager } from "../src/core/session-manager.js";
import { SettingsManager } from "../src/core/settings-manager.js";
import type { BashOperations } from "../src/core/tools/bash.js";
import { createHarness, getAssistantTexts, getUserTexts, type Harness } from "./suite/harness.js";
import { createDeferred } from "./suite/scheduling.js";
import { createTestResourceLoader } from "./utilities.js";

function heartbeatJob(): AgentCronJob {
	return {
		id: "heartbeat-reliability",
		status: "active",
		source: "heartbeat",
		activeSessionId: "active-reliability",
		sessionId: "session-reliability",
		sessionFile: "/tmp/session.jsonl",
		cwd: "/tmp",
		prompt: "check heartbeat",
		schedule: { kind: "interval", expression: "every 5m", intervalMs: 300_000 },
		createdAt: "2026-01-01T00:00:00.000Z",
		updatedAt: "2026-01-01T00:00:00.000Z",
		nextRunAt: "2026-01-01T00:05:00.000Z",
		runCount: 0,
	};
}

function makeAbortAwareStream(onStarted?: () => void, onAborted?: () => void) {
	return (_model: unknown, _context: unknown, options?: { signal?: AbortSignal }) => {
		const stream = createAssistantMessageEventStream();
		onStarted?.();
		const finishAborted = () => {
			onAborted?.();
			stream.push({
				type: "error",
				reason: "aborted",
				error: {
					role: "assistant",
					content: [{ type: "text", text: "partial" }],
					api: "faux-api",
					provider: "faux",
					model: "faux-1",
					usage: {
						input: 0,
						output: 0,
						cacheRead: 0,
						cacheWrite: 0,
						totalTokens: 0,
						cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
					},
					stopReason: "aborted",
					errorMessage: "Request was aborted",
					timestamp: Date.now(),
				},
			});
		};
		if (options?.signal?.aborted) {
			queueMicrotask(finishAborted);
		} else {
			options?.signal?.addEventListener("abort", finishAborted, { once: true });
		}
		return stream;
	};
}

describe("AgentSession & AgentSessionRuntime reliability (Bugs 1-8)", () => {
	let tempAgentDir: string;
	const originalAgentDir = process.env.PI_CODING_AGENT_DIR;
	const harnesses: Harness[] = [];
	const cleanups: Array<() => void | Promise<void>> = [];

	beforeEach(() => {
		tempAgentDir = mkdtempSync(join(tmpdir(), "pi-session-reliability-"));
		process.env.PI_CODING_AGENT_DIR = tempAgentDir;
	});

	afterEach(async () => {
		while (cleanups.length > 0) {
			const fn = cleanups.pop()!;
			await fn();
		}
		while (harnesses.length > 0) {
			harnesses.pop()!.cleanup();
		}
		if (originalAgentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
		else process.env.PI_CODING_AGENT_DIR = originalAgentDir;
		rmSync(tempAgentDir, { recursive: true, force: true });
	});

	// -------------------------------------------------------------------------
	// Bug 1 (Critical): Infinite microtask livelock in _waitForIdleOrSettlement()
	// -------------------------------------------------------------------------
	describe("Bug 1: no microtask livelock when preselected action is deferred by _pumpSessionInputs()", () => {
		it("does not preselect or microtask-livelock when promptHeartbeat arrives during busy bash execution", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;

			const bashStarted = createDeferred();
			const releaseBash = createDeferred<{ exitCode: number | null }>();
			const operations: BashOperations = {
				exec: async () => {
					bashStarted.resolve();
					return await releaseBash.promise;
				},
			};
			const bashPromise = session.executeBash("long-running", undefined, { operations });
			await bashStarted.promise;
			expect(session.isBashRunning).toBe(true);

			harness.setResponses([fauxAssistantMessage("heartbeat handled")]);
			// Trigger matching daemon-mode.ts: promptHeartbeat without queueIfBusy: true while bash is running.
			const admitted = createDeferred();
			const heartbeatPromise = session.promptHeartbeat(heartbeatJob(), {
				streamingBehavior: "followUp",
				source: "rpc",
				admissionCommitted: () => admitted.resolve(),
			});
			await admitted.promise;
			await session.waitForSessionInputIdle();

			const internals = session as unknown as {
				_actionStore: ActionStore<SessionAction>;
				_sessionInputCheckpointWaiters: Set<() => void>;
			};
			// Must be queued (never stuck in "selected").
			expect(internals._actionStore.activeActions().some((a) => a.lifecycle.state === "selected")).toBe(false);
			expect(internals._actionStore.queuedActions().length).toBe(1);

			let loopTicks = 0;
			const origWaitForIdle = session.agent.waitForIdle.bind(session.agent);
			vi.spyOn(session.agent, "waitForIdle").mockImplementation(async () => {
				loopTicks++;
				if (loopTicks === 50) releaseBash.resolve({ exitCode: 0 });
				return await origWaitForIdle();
			});

			const waitParked = createDeferred();
			const origAdd = internals._sessionInputCheckpointWaiters.add.bind(internals._sessionInputCheckpointWaiters);
			const addSpy = vi.spyOn(internals._sessionInputCheckpointWaiters, "add").mockImplementation((waiter) => {
				waitParked.resolve();
				return origAdd(waiter);
			});

			const idle = session.waitForIdle();
			try {
				await waitParked.promise;
				expect(loopTicks).toBe(0);
			} finally {
				addSpy.mockRestore();
				releaseBash.resolve({ exitCode: 0 });
			}

			await Promise.all([idle, bashPromise, heartbeatPromise]);
			expect(loopTicks).toBeLessThan(20);
			expect(getAssistantTexts(harness)).toContain("heartbeat handled");
		});

		it("rolls back a preselected action to queued when _pumpSessionInputs() defers due to busy state", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;
			harness.setResponses([fauxAssistantMessage("delivered after bash")]);

			const internals = session as unknown as {
				_actionStore: ActionStore<SessionAction>;
				_pumpSessionInputs(epoch: number): Promise<void>;
				_sessionInputPumpEpoch: number;
				_sessionInputCheckpointWaiters: Set<() => void>;
			};

			// Block the pump temporarily so we can place an action in "selected" before bash starts,
			// simulating the race between _admitSessionInput() and _pumpSessionInputs().
			const pumpScheduled = createDeferred();
			const pumpSpy = vi
				.spyOn(session as unknown as { _scheduleSessionInputPump(): void }, "_scheduleSessionInputPump")
				.mockImplementation(() => {
					pumpScheduled.resolve();
				});
			const promptPromise = session.prompt("race-prompt");
			await pumpScheduled.promise;
			expect(internals._actionStore.activeActions().some((a) => a.lifecycle.state === "selected")).toBe(true);
			pumpSpy.mockRestore();

			// Now bash starts before the pump runs.
			const bashStarted = createDeferred();
			const releaseBash = createDeferred<{ exitCode: number | null }>();
			const bashPromise = session.executeBash("blocker", undefined, {
				operations: {
					exec: async () => {
						bashStarted.resolve();
						return await releaseBash.promise;
					},
				},
			});
			await bashStarted.promise;

			// Running the pump while bash is active must roll back "selected" -> "queued".
			await internals._pumpSessionInputs(internals._sessionInputPumpEpoch);
			expect(internals._actionStore.activeActions().some((a) => a.lifecycle.state === "selected")).toBe(false);
			expect(internals._actionStore.queuedActions().length).toBe(1);

			let agentWaitCalls = 0;
			const origWait = session.agent.waitForIdle.bind(session.agent);
			vi.spyOn(session.agent, "waitForIdle").mockImplementation(async () => {
				agentWaitCalls++;
				if (agentWaitCalls === 50) releaseBash.resolve({ exitCode: 0 });
				return await origWait();
			});

			const waitParked = createDeferred();
			const origAdd = internals._sessionInputCheckpointWaiters.add.bind(internals._sessionInputCheckpointWaiters);
			const addSpy = vi.spyOn(internals._sessionInputCheckpointWaiters, "add").mockImplementation((waiter) => {
				waitParked.resolve();
				return origAdd(waiter);
			});

			const idle = session.waitForIdle();
			try {
				await waitParked.promise;
				expect(agentWaitCalls).toBe(0);
			} finally {
				addSpy.mockRestore();
				releaseBash.resolve({ exitCode: 0 });
			}
			await Promise.all([idle, bashPromise, promptPromise]);
			expect(agentWaitCalls).toBeLessThan(20);
			expect(getAssistantTexts(harness)).toEqual(["delivered after bash"]);
		});
	});

	// -------------------------------------------------------------------------
	// Bug 2 (Critical): dispose() and AgentSessionRuntime transitions abort active work
	// -------------------------------------------------------------------------
	describe("Bug 2: AgentSession.dispose() and AgentSessionRuntime transitions abort active work", () => {
		it("dispose() aborts active auto-retry backoff, settles waitForRetry, and never fires agent.continue()", async () => {
			vi.useFakeTimers();
			try {
				const harness = await createHarness({
					settings: { retry: { enabled: true, maxRetries: 3, baseDelayMs: 60_000 } },
				});
				harnesses.push(harness);
				const session = harness.session;
				const continueSpy = vi.spyOn(session.agent, "continue");

				const retryStarted = createDeferred();
				session.subscribe((event) => {
					if (event.type === "auto_retry_start") retryStarted.resolve();
				});

				harness.setResponses([
					fauxAssistantMessage("rate limit", {
						stopReason: "error",
						errorMessage: "429 rate_limit_exceeded",
					}),
				]);

				const promptPromise = session.prompt("trigger retry");
				await retryStarted.promise;
				expect(session.isRetrying).toBe(true);

				const internals = session as unknown as {
					_retryAbortController?: AbortController;
					waitForRetry(): Promise<void>;
				};
				const retryController = internals._retryAbortController;
				expect(retryController).toBeDefined();
				expect(retryController!.signal.aborted).toBe(false);

				const retryDone = internals.waitForRetry();
				session.dispose();

				expect(retryController!.signal.aborted).toBe(true);
				await retryDone;
				await promptPromise.catch(() => undefined);
				await vi.advanceTimersByTimeAsync(120_000);
				expect(session.isRetrying).toBe(false);
				expect(continueSpy).not.toHaveBeenCalled();
			} finally {
				vi.useRealTimers();
			}
		});

		it("dispose() aborts active compaction without writing compaction entry or reconnecting to agent", async () => {
			const harness = await createHarness({
				persistSession: true,
				settings: { compaction: { keepRecentTokens: 1 } },
			});
			harnesses.push(harness);
			const session = harness.session;

			harness.setResponses([fauxAssistantMessage("a1"), fauxAssistantMessage("a2")]);
			await session.prompt("turn 1");
			await session.prompt("turn 2");

			const compactStarted = createDeferred();
			const compactAborted = createDeferred();
			const compactRelease = createDeferred();
			const internals = session as unknown as {
				_completeSimple: unknown;
				_unsubscribeAgent?: () => void;
			};
			internals._completeSimple = vi.fn(
				async (_model: unknown, _ctx: unknown, options?: { signal?: AbortSignal }) => {
					compactStarted.resolve();
					options?.signal?.addEventListener("abort", () => {
						compactAborted.resolve();
						compactRelease.resolve();
					});
					await compactRelease.promise;
					return fauxAssistantMessage("late summary");
				},
			);

			const compactPromise = session.compact();
			await compactStarted.promise;
			expect(session.isCompacting).toBe(true);

			session.dispose();
			await compactAborted.promise;
			await expect(compactPromise).rejects.toThrow("Compaction cancelled");
			// Must NOT reconnect to agent or persist a compaction entry after dispose().
			expect(internals._unsubscribeAgent).toBeUndefined();
			expect(session.sessionManager.getEntries().some((e) => e.type === "compaction")).toBe(false);
		});

		it("dispose() aborts active bash execution and active LLM stream", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;

			const bashStarted = createDeferred();
			const bashSignalAborted = createDeferred();
			const bashPromise = session.executeBash("sleep 60", undefined, {
				operations: {
					exec: async (_cmd, _cwd, opts) => {
						bashStarted.resolve();
						await new Promise<void>((resolve) => {
							opts.signal?.addEventListener("abort", () => {
								bashSignalAborted.resolve();
								resolve();
							});
						});
						return { exitCode: null };
					},
				},
			});
			await bashStarted.promise;
			expect(session.isBashRunning).toBe(true);

			const abortSpy = vi.spyOn(session.agent, "abort");
			session.dispose();
			await bashSignalAborted.promise;
			await bashPromise;
			expect(abortSpy).toHaveBeenCalled();
			expect(session.isBashRunning).toBe(false);
			// Disposed session must not record bash result into history.
			expect(session.messages.some((m) => m.role === "bashExecution")).toBe(false);
		});

		it("dispose() aborts an active branch summary during navigateTree()", async () => {
			const harness = await createHarness({ persistSession: true });
			harnesses.push(harness);
			const session = harness.session;

			harness.setResponses([fauxAssistantMessage("one"), fauxAssistantMessage("two")]);
			await session.prompt("first");
			const firstEntry = session.sessionManager.getEntries().find((e) => e.type === "message")!;
			await session.prompt("second");

			const sumStarted = createDeferred();
			const sumAborted = createDeferred();
			const internals = session as unknown as { _completeSimple: unknown };
			internals._completeSimple = vi.fn(
				async (_model: unknown, _ctx: unknown, options?: { signal?: AbortSignal }) => {
					sumStarted.resolve();
					await new Promise<void>((resolve) => {
						options?.signal?.addEventListener("abort", () => {
							sumAborted.resolve();
							resolve();
						});
					});
					return {
						...fauxAssistantMessage(""),
						stopReason: "aborted" as const,
					};
				},
			);

			const navPromise = session.navigateTree(firstEntry.id, { summarize: true });
			await sumStarted.promise;
			expect(session.isBranchSummarizing).toBe(true);

			session.dispose();
			await sumAborted.promise;
			await expect(navPromise).resolves.toMatchObject({ cancelled: true, aborted: true });
			expect(session.isBranchSummarizing).toBe(false);
		});

		it.each(["newSession", "switchSession", "fork", "importFromJsonl", "dispose"] as const)(
			"AgentSessionRuntime.%s() aborts an active bash command and active stream before teardown",
			async (transition) => {
				const workDir = mkdtempSync(join(tmpdir(), `pi-rt-abort-${transition}-`));
				const faux = registerFauxProvider({ models: [{ id: "faux-1" }] });
				faux.setResponses([fauxAssistantMessage("seed reply")]);
				const authStorage = AuthStorage.inMemory();
				authStorage.setRuntimeApiKey(faux.getModel().provider, "faux-key");

				const createRuntime: CreateAgentSessionRuntimeFactory = async (runtimeOptions) => {
					const services = await createAgentSessionServices({
						cwd: runtimeOptions.cwd,
						agentDir: workDir,
						authStorage,
						resourceLoaderOptions: {
							extensionFactories: [
								(pi: ExtensionAPI) => {
									pi.registerProvider(faux.getModel().provider, {
										baseUrl: faux.getModel().baseUrl,
										apiKey: "faux-key",
										api: faux.api,
										models: faux.models.map((m) => ({
											id: m.id,
											name: m.name,
											api: m.api,
											reasoning: m.reasoning,
											input: m.input,
											cost: m.cost,
											contextWindow: m.contextWindow,
											maxTokens: m.maxTokens,
										})),
									});
								},
							],
							noSkills: true,
							noPromptTemplates: true,
							noThemes: true,
						},
					});
					return {
						...(await createAgentSessionFromServices({
							services,
							sessionManager: runtimeOptions.sessionManager,
							sessionStartEvent: runtimeOptions.sessionStartEvent,
							model: faux.getModel(),
						})),
						services,
						diagnostics: services.diagnostics,
					};
				};

				const sessionsDir = join(workDir, "sessions");
				const runtime = await createAgentSessionRuntime(createRuntime, {
					cwd: workDir,
					agentDir: workDir,
					sessionManager: SessionManager.create(workDir, sessionsDir),
				});
				await runtime.session.bindExtensions({});
				cleanups.push(async () => {
					await runtime.dispose().catch(() => undefined);
					faux.unregister();
					if (existsSync(workDir)) rmSync(workDir, { recursive: true, force: true });
				});

				// Create one persisted turn so fork has a valid user message entry.
				await runtime.session.prompt("seed prompt");
				const forkEntry = runtime.session.getUserMessagesForForking()[0];

				// Prepare target session files for switchSession / importFromJsonl.
				const otherSm = SessionManager.create(workDir, sessionsDir);
				otherSm.appendMessage({ role: "user", content: "other", timestamp: Date.now() });
				const otherSessionFile = otherSm.getSessionFile()!;
				const importSource = join(workDir, "import-source.jsonl");
				writeFileSync(
					importSource,
					`${JSON.stringify({
						type: "session",
						version: 3,
						id: "imported-session",
						timestamp: new Date().toISOString(),
						cwd: workDir,
					})}
`,
					"utf-8",
				);

				// Start an active abort-aware stream AND an active bash command on the old session.
				const oldSession = runtime.session;
				const streamStarted = createDeferred();
				const streamAborted = createDeferred();
				const bashStarted = createDeferred();
				const bashAborted = createDeferred();

				oldSession.agent.streamFn = makeAbortAwareStream(
					() => streamStarted.resolve(),
					() => streamAborted.resolve(),
				) as typeof oldSession.agent.streamFn;
				const activeTurn = oldSession.prompt("in-flight stream").catch(() => undefined);
				await streamStarted.promise;

				const activeBash = oldSession.executeBash("sleep 60", undefined, {
					operations: {
						exec: async (_cmd, _cwd, opts) => {
							bashStarted.resolve();
							await new Promise<void>((resolve) => {
								opts.signal?.addEventListener("abort", () => {
									bashAborted.resolve();
									resolve();
								});
							});
							return { exitCode: null };
						},
					},
				});
				await bashStarted.promise;
				expect(oldSession.isStreaming).toBe(true);
				expect(oldSession.isBashRunning).toBe(true);

				if (transition === "newSession") {
					await runtime.newSession();
				} else if (transition === "switchSession") {
					await runtime.switchSession(otherSessionFile);
				} else if (transition === "fork") {
					await runtime.fork(forkEntry.entryId);
				} else if (transition === "importFromJsonl") {
					await runtime.importFromJsonl(importSource);
				} else {
					await runtime.dispose();
				}

				await Promise.all([streamAborted.promise, bashAborted.promise, activeTurn, activeBash]);
				expect(oldSession.isStreaming).toBe(false);
				expect(oldSession.isBashRunning).toBe(false);
			},
		);
	});

	// -------------------------------------------------------------------------
	// Bug 3 (Critical): compact() disconnects AFTER abort() and guards overlap
	// -------------------------------------------------------------------------
	describe("Bug 3: compact() preserves abort terminal events and guards concurrent calls", () => {
		it("keeps agent subscribed during abort so aborted terminal events persist and settle active actions", async () => {
			const harness = await createHarness({
				persistSession: true,
				settings: { compaction: { keepRecentTokens: 1 } },
			});
			harnesses.push(harness);
			const session = harness.session;

			// Seed initial turn so there is history to compact.
			harness.setResponses([fauxAssistantMessage("seed answer")]);
			await session.prompt("seed turn");

			const streamStarted = createDeferred();
			const originalStreamFn = session.agent.streamFn;
			session.agent.streamFn = makeAbortAwareStream(() => streamStarted.resolve()) as typeof session.agent.streamFn;

			const observedEvents: AgentSessionEvent[] = [];
			session.subscribe((event) => observedEvents.push(event));

			const activeTurn = session.prompt("aborted-by-compact");
			await streamStarted.promise;
			expect(session.isStreaming).toBe(true);
			expect(session.unfinishedActionCount).toBe(1);

			// Restore summary completion for compact().
			const internals = session as unknown as { _completeSimple: unknown };
			internals._completeSimple = vi.fn(async () => fauxAssistantMessage("Compacted summary"));

			const result = await session.compact();
			await activeTurn;
			session.agent.streamFn = originalStreamFn;

			expect(result.summary).toContain("Compacted summary");
			// Abort-path terminal events MUST have reached subscribers before compaction ran!
			const abortAgentEndIndex = observedEvents.findIndex((e) => e.type === "agent_end");
			const compactStartIndex = observedEvents.findIndex((e) => e.type === "compaction_start");
			expect(abortAgentEndIndex).toBeGreaterThanOrEqual(0);
			expect(compactStartIndex).toBeGreaterThan(abortAgentEndIndex);
			expect(
				observedEvents.some(
					(e) => e.type === "message_end" && e.message.role === "assistant" && e.message.stopReason === "aborted",
				),
			).toBe(true);
			// Active action must have settled cleanly (not wedged with unfinishedActionCount > 0).
			expect(session.unfinishedActionCount).toBe(0);
			await session.waitForIdle();
		});

		it("rejects overlapping compact() calls without clobbering the active compaction controller or reconnecting early", async () => {
			const harness = await createHarness({
				persistSession: true,
				settings: { compaction: { keepRecentTokens: 1 } },
			});
			harnesses.push(harness);
			const session = harness.session;

			harness.setResponses([fauxAssistantMessage("a1"), fauxAssistantMessage("a2")]);
			await session.prompt("t1");
			await session.prompt("t2");

			const summaryStarted = createDeferred();
			const releaseSummary = createDeferred();
			const internals = session as unknown as {
				_completeSimple: unknown;
				_compactionAbortController?: AbortController;
				_unsubscribeAgent?: () => void;
			};
			internals._completeSimple = vi.fn(async () => {
				summaryStarted.resolve();
				await releaseSummary.promise;
				return fauxAssistantMessage("First compaction wins");
			});

			const firstCompact = session.compact("first");
			await summaryStarted.promise;
			const firstController = internals._compactionAbortController;
			expect(firstController).toBeDefined();
			expect(internals._unsubscribeAgent).toBeUndefined();

			// Second concurrent compact() must reject without touching firstController or reconnecting agent.
			await expect(session.compact("second")).rejects.toThrow("Compaction is already in progress.");
			expect(internals._compactionAbortController).toBe(firstController);
			expect(firstController!.signal.aborted).toBe(false);
			expect(internals._unsubscribeAgent).toBeUndefined();
			expect(session.isCompacting).toBe(true);

			releaseSummary.resolve();
			const res = await firstCompact;
			expect(res.summary).toContain("First compaction wins");
			expect(session.isCompacting).toBe(false);
			expect(internals._unsubscribeAgent).toBeDefined();
		});

		it("rejects a second compact() arriving while the first compact() is still awaiting abort()", async () => {
			const harness = await createHarness({
				persistSession: true,
				settings: { compaction: { keepRecentTokens: 1 } },
			});
			harnesses.push(harness);
			const session = harness.session;

			harness.setResponses([fauxAssistantMessage("a1"), fauxAssistantMessage("a2")]);
			await session.prompt("t1");
			await session.prompt("t2");

			const abortEntered = createDeferred();
			const releaseAbort = createDeferred();
			const origAbort = session.abort.bind(session);
			vi.spyOn(session, "abort").mockImplementationOnce(async () => {
				abortEntered.resolve();
				await releaseAbort.promise;
				await origAbort();
			});

			const internals = session as unknown as { _completeSimple: unknown };
			internals._completeSimple = vi.fn(async () => fauxAssistantMessage("Serialized summary"));

			const firstCompact = session.compact("first");
			await abortEntered.promise;

			// Second compact arrives during first's await this.abort() window.
			await expect(session.compact("second")).rejects.toThrow("Compaction is already in progress.");

			releaseAbort.resolve();
			const res = await firstCompact;
			expect(res.summary).toContain("Serialized summary");
		});
	});

	// -------------------------------------------------------------------------
	// Bug 4 (High): waitForHeadlessIdle() & waitForRlmQuiescence() after abort
	// -------------------------------------------------------------------------
	describe("Bug 4: waitForHeadlessIdle() and waitForRlmQuiescence() do not deadlock when suspended with queued messages", () => {
		it("waitForHeadlessIdle() and waitForRlmQuiescence() resolve promptly after requestAbort()/abort() with visible queued messages", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;

			await session.followUp("preserved queued message");
			await session.abort();
			expect(session.isQueuedWorkSuspended).toBe(true);
			expect(session.getFollowUpMessages()).toEqual(["preserved queued message"]);

			await expect(session.waitForHeadlessIdle()).resolves.toBeUndefined();
			await expect(session.waitForRlmQuiescence()).resolves.toBeUndefined();
			await expect(session.waitForIdle({ ignoreSuspended: true })).resolves.toBeUndefined();
			// Preserved visible queued message remains intact until explicitly resumed or cleared.
			expect(session.getFollowUpMessages()).toEqual(["preserved queued message"]);
		});

		it("parent waitForRlmQuiescence() does not deadlock when a registered child has suspended visible queued messages", async () => {
			const parentHarness = await createHarness();
			const childHarness = await createHarness({ rlmDepth: 1 });
			harnesses.push(parentHarness, childHarness);

			await childHarness.session.followUp("child preserved queued");
			childHarness.session.requestAbort();
			expect(parentHarness.session.registerRlmChildSession("child-suspended", childHarness.session)).toBe(true);

			await expect(parentHarness.session.waitForRlmQuiescence()).resolves.toBeUndefined();
		});

		it("cancelling waitForRlmQuiescence() while parked behind queuedWorkPause cleans up _sessionInputCheckpointWaiters", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;
			const pause = session.acquireQueuedWorkPause();
			await session.followUp("paused queued message", undefined, { resumeIfIdle: true });

			const internals = session as unknown as { _sessionInputCheckpointWaiters: Set<() => void> };
			const waiterAdded = createDeferred();
			const waiterDeleted = createDeferred();
			const origAdd = internals._sessionInputCheckpointWaiters.add.bind(internals._sessionInputCheckpointWaiters);
			const origDelete = internals._sessionInputCheckpointWaiters.delete.bind(
				internals._sessionInputCheckpointWaiters,
			);
			const addSpy = vi.spyOn(internals._sessionInputCheckpointWaiters, "add").mockImplementation((waiter) => {
				const res = origAdd(waiter);
				waiterAdded.resolve();
				return res;
			});
			const deleteSpy = vi.spyOn(internals._sessionInputCheckpointWaiters, "delete").mockImplementation((waiter) => {
				const res = origDelete(waiter);
				if (internals._sessionInputCheckpointWaiters.size === 0) waiterDeleted.resolve();
				return res;
			});

			const controller = new AbortController();
			try {
				const quiescence = session.waitForRlmQuiescence(controller.signal);
				await waiterAdded.promise;
				expect(internals._sessionInputCheckpointWaiters.size).toBeGreaterThan(0);

				controller.abort();
				await expect(quiescence).rejects.toThrow("RLM quiescence wait cancelled");
				await waiterDeleted.promise;
				expect(internals._sessionInputCheckpointWaiters.size).toBe(0);
			} finally {
				addSpy.mockRestore();
				deleteSpy.mockRestore();
				session.clearQueue();
				pause.release();
			}
		});
	});

	// -------------------------------------------------------------------------
	// Bug 5 (High): executeBash() schedules session input pump in finally
	// -------------------------------------------------------------------------
	describe("Bug 5: executeBash() drains queued session inputs in finally", () => {
		it("automatically pumps queued inputs admitted while executeBash() runs without needing waitForIdle()", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;

			const bashStarted = createDeferred();
			const releaseBash = createDeferred<{ exitCode: number | null }>();
			const bashPromise = session.executeBash("echo hi", undefined, {
				operations: {
					exec: async () => {
						bashStarted.resolve();
						return await releaseBash.promise;
					},
				},
			});
			await bashStarted.promise;
			expect(session.isBashRunning).toBe(true);

			const responseDelivered = createDeferred();
			const turnFinished = createDeferred();
			session.subscribe((event) => {
				if (event.type === "agent_end") turnFinished.resolve();
			});
			harness.setResponses([
				() => {
					responseDelivered.resolve();
					return fauxAssistantMessage("drained after bash");
				},
			]);

			// Admit a follow-up with resumeIfIdle while bash is running; do NOT call waitForIdle().
			await expect(session.followUp("queued during executeBash", undefined, { resumeIfIdle: true })).resolves.toBe(
				true,
			);
			expect(session.getFollowUpMessages()).toEqual(["queued during executeBash"]);

			releaseBash.resolve({ exitCode: 0 });
			await bashPromise;

			// Without calling waitForIdle() or any manual wake, the queued follow-up must run automatically.
			await responseDelivered.promise;
			await turnFinished.promise;
			expect(getAssistantTexts(harness)).toEqual(["drained after bash"]);
		});
	});

	// -------------------------------------------------------------------------
	// Bug 6 (High): followUp admitted during post-compaction continuation turn
	// -------------------------------------------------------------------------
	describe("Bug 6: followUp queued during post-compaction continuation is drained automatically", () => {
		it("pumps a followUp admitted while _runScheduledPostCompactionContinue() streams via agent.continue()", async () => {
			const bigTool: AgentTool = {
				name: "big",
				label: "big",
				description: "produce large output to trigger threshold compaction",
				parameters: Type.Object({}),
				execute: async () => ({
					content: [{ type: "text", text: "z".repeat(26_000) }],
					details: {},
				}),
			};
			const extensionCompaction = () => (pi: ExtensionAPI) => {
				pi.on("session_before_compact", (event) => ({
					compaction: {
						summary: "Threshold summary",
						firstKeptEntryId: event.preparation.firstKeptEntryId,
						tokensBefore: event.preparation.tokensBefore,
					},
				}));
			};

			const harness = await createHarness({
				tools: [bigTool],
				settings: { compaction: { enabled: true, reserveTokens: 500, keepRecentTokens: 1 } },
				models: [{ id: "faux-1", contextWindow: 6_000 }],
				persistSession: true,
				extensionFactories: [extensionCompaction()],
			});
			harnesses.push(harness);
			const session = harness.session;

			const continuationStarted = createDeferred();
			const releaseContinuation = createDeferred();
			const followUpAnswered = createDeferred();
			const followUpTurnFinished = createDeferred();
			let followUpDispatched = false;
			session.subscribe((event) => {
				if (event.type === "agent_end" && followUpDispatched) {
					followUpTurnFinished.resolve();
				}
			});

			harness.setResponses([
				fauxAssistantMessage(fauxToolCall("big", {}), { stopReason: "toolUse" }),
				async () => {
					continuationStarted.resolve();
					await releaseContinuation.promise;
					return fauxAssistantMessage("post-compaction continuation answer");
				},
				() => {
					followUpDispatched = true;
					followUpAnswered.resolve();
					return fauxAssistantMessage("follow-up drained cleanly");
				},
			]);

			// First prompt hits threshold compaction, which schedules _runScheduledPostCompactionContinue() -> agent.continue().
			await session.prompt("run tool to trigger compaction");
			await continuationStarted.promise;
			expect(session.isStreaming).toBe(true);

			// Admit a followUp while the post-compaction continuation turn is actively streaming.
			await expect(session.followUp("follow-up during post-compaction continue")).resolves.toBe(true);

			// Finish the continuation turn WITHOUT calling waitForIdle() or resumeQueuedWork().
			releaseContinuation.resolve();

			// The queued followUp must be pumped automatically!
			await followUpAnswered.promise;
			await followUpTurnFinished.promise;
			expect(getAssistantTexts(harness)).toContain("follow-up drained cleanly");
			expect(getUserTexts(harness)).toContain("follow-up during post-compaction continue");
		});
	});

	// -------------------------------------------------------------------------
	// Bug 7 (High): constructor void this._restoreQuotaPark() error & disposal guards
	// -------------------------------------------------------------------------
	describe("Bug 7: _restoreQuotaPark() catches rejections and guards disposal", () => {
		function createSessionWithQuotaPark(
			sessionManager: SessionManager,
			restoreHook?: (session: AgentSession) => void,
		): { session: AgentSession; cleanup: () => void } {
			const faux = registerFauxProvider({ models: [{ id: "faux-1" }] });
			const authStorage = AuthStorage.inMemory();
			authStorage.setRuntimeApiKey(faux.getModel().provider, "faux-key");
			const modelRegistry = ModelRegistry.inMemory(authStorage);
			const agent = new Agent({
				getApiKey: () => "faux-key",
				initialState: {
					model: faux.getModel(),
					systemPrompt: "test",
					tools: [],
				},
				convertToLlm,
			});
			const session = new AgentSession({
				agent,
				sessionManager,
				settingsManager: SettingsManager.inMemory(),
				cwd: tempAgentDir,
				modelRegistry,
				resourceLoader: createTestResourceLoader(),
			});
			restoreHook?.(session);
			return {
				session,
				cleanup: () => {
					session.dispose();
					faux.unregister();
				},
			};
		}

		it("does not emit unhandledRejection when _restoreQuotaPark() rejects during construction", async () => {
			const sm = SessionManager.create(tempAgentDir, join(tempAgentDir, "sessions-qp-err"));
			sm.appendCustomEntry("provider_quota_park", {
				resumeAt: new Date(Date.now() + 60_000).toISOString(),
				parkCount: 1,
				jobId: "job-broken",
			});

			const proto = AgentSession.prototype as unknown as {
				_restoreQuotaWakeJob: (jobId: string | undefined, resumeAtMs: number) => Promise<string | undefined>;
			};
			const rejected = createDeferred();
			const spy = vi.spyOn(proto, "_restoreQuotaWakeJob").mockImplementationOnce(async () => {
				rejected.resolve();
				throw new Error("cron store I/O failure");
			});

			const unhandled: unknown[] = [];
			const onUnhandled = (reason: unknown) => unhandled.push(reason);
			process.on("unhandledRejection", onUnhandled);
			try {
				const created = createSessionWithQuotaPark(sm);
				cleanups.push(created.cleanup);
				await rejected.promise;
				// Advance one event-loop turn so Node emits unhandledRejection if any rejection was uncaught.
				await new Promise<void>((resolve) => setImmediate(resolve));
				expect(spy).toHaveBeenCalledTimes(1);
				expect(unhandled).toEqual([]);
			} finally {
				process.off("unhandledRejection", onUnhandled);
				spy.mockRestore();
			}
		});

		it("does not arm a wake timer or append JSONL entries if disposed before _restoreQuotaPark() resolves", async () => {
			const sm = SessionManager.create(tempAgentDir, join(tempAgentDir, "sessions-qp-dispose"));
			sm.appendCustomEntry("provider_quota_park", {
				resumeAt: new Date(Date.now() + 60_000).toISOString(),
				parkCount: 1,
				jobId: "job-old",
			});
			const entryCountBefore = sm.getEntries().length;

			const restoreEntered = createDeferred();
			const releaseRestore = createDeferred<string | undefined>();
			const proto = AgentSession.prototype as unknown as {
				_restoreQuotaPark: () => Promise<void>;
				_restoreQuotaWakeJob: (jobId: string | undefined, resumeAtMs: number) => Promise<string | undefined>;
			};
			let restoreDone: Promise<void> | undefined;
			const origRestore = proto._restoreQuotaPark;
			const restoreSpy = vi.spyOn(proto, "_restoreQuotaPark").mockImplementationOnce(function (this: AgentSession) {
				restoreDone = origRestore.call(this);
				return restoreDone;
			});
			const spy = vi.spyOn(proto, "_restoreQuotaWakeJob").mockImplementationOnce(async () => {
				restoreEntered.resolve();
				return await releaseRestore.promise;
			});

			try {
				const created = createSessionWithQuotaPark(sm);
				cleanups.push(created.cleanup);
				await restoreEntered.promise;

				// Dispose while _restoreQuotaWakeJob is still in flight.
				created.session.dispose();
				// Now resolve with a rebuilt job ID — must be ignored on the disposed session!
				releaseRestore.resolve("job-rebuilt-after-dispose");
				await restoreDone;

				const internals = created.session as unknown as { _quotaPark?: { timer?: unknown } };
				expect(internals._quotaPark).toBeUndefined();
				expect(sm.getEntries().length).toBe(entryCountBefore);
			} finally {
				restoreSpy.mockRestore();
				spy.mockRestore();
			}
		});
	});

	// -------------------------------------------------------------------------
	// Bug 8 (Medium): mutateQueuedMessage() preserves update-restart suspension
	// -------------------------------------------------------------------------
	describe("Bug 8: mutateQueuedMessage() preserves _sessionInputSuspendedForUpdateRestart", () => {
		it("does not resume queued work on delete or replace during an update-restart suspension", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;
			harness.setResponses([fauxAssistantMessage("should only run after explicit resume")]);

			await session.followUp("keep-me");
			await session.followUp("delete-me");
			session.abortForUpdateRestart();

			const internals = session as unknown as { _sessionInputSuspendedForUpdateRestart: boolean };
			expect(session.isQueuedWorkSuspended).toBe(true);
			expect(internals._sessionInputSuspendedForUpdateRestart).toBe(true);

			// Delete must apply without clearing update-restart suspension or starting a turn.
			expect(session.mutateQueuedMessage("followUp", 1, "delete-me", { type: "delete" })).toBe("applied");
			expect(session.isQueuedWorkSuspended).toBe(true);
			expect(internals._sessionInputSuspendedForUpdateRestart).toBe(true);
			expect(session.getFollowUpMessages()).toEqual(["keep-me"]);

			// Replace must apply without clearing update-restart suspension or starting a turn.
			expect(
				session.mutateQueuedMessage("followUp", 0, "keep-me", {
					type: "replace",
					text: "edited-during-restart",
					lane: "followUp",
				}),
			).toBe("applied");
			expect(session.isQueuedWorkSuspended).toBe(true);
			expect(internals._sessionInputSuspendedForUpdateRestart).toBe(true);

			await session.waitForSessionInputIdle();
			await session.agent.waitForIdle();
			expect(getAssistantTexts(harness)).toEqual([]);
			expect(session.getFollowUpMessages()).toEqual(["edited-during-restart"]);

			// Explicit resumeQueuedWork() lifts the suspension and delivers the edited message.
			session.resumeQueuedWork();
			await session.waitForIdle();
			expect(internals._sessionInputSuspendedForUpdateRestart).toBe(false);
			expect(getUserTexts(harness)).toEqual(["edited-during-restart"]);
			expect(getAssistantTexts(harness)).toEqual(["should only run after explicit resume"]);
		});

		it("abortForUpdateRestart() rolls back any preselected action so waitForHeadlessIdle() resolves cleanly", async () => {
			const harness = await createHarness();
			harnesses.push(harness);
			const session = harness.session;
			harness.setResponses([fauxAssistantMessage("resumed after restart rollback")]);
			const internals = session as unknown as { _actionStore: ActionStore<SessionAction> };

			const pumpScheduled = createDeferred();
			const pumpSpy = vi
				.spyOn(session as unknown as { _scheduleSessionInputPump(): void }, "_scheduleSessionInputPump")
				.mockImplementation(() => {
					pumpScheduled.resolve();
				});
			const promptPromise = session.prompt("preselected-before-restart");
			await pumpScheduled.promise;
			expect(internals._actionStore.activeActions().some((a) => a.lifecycle.state === "selected")).toBe(true);
			pumpSpy.mockRestore();

			session.abortForUpdateRestart();
			expect(internals._actionStore.activeActions().some((a) => a.lifecycle.state === "selected")).toBe(false);
			expect(internals._actionStore.queuedActions().length).toBe(1);
			await expect(session.waitForHeadlessIdle()).resolves.toBeUndefined();

			session.resumeQueuedWork();
			await promptPromise;
			expect(getAssistantTexts(harness)).toEqual(["resumed after restart rollback"]);
		});
	});
});
