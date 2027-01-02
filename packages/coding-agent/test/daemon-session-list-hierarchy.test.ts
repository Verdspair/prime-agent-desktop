import { mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { AgentMessage } from "@earendil-works/pi-agent-core";
import { afterEach, describe, expect, it } from "vitest";
import type { AgentCronJob } from "../src/core/cron-jobs.js";
import type { SessionInfo } from "../src/core/session-manager.js";
import type { ActiveSessionState, DaemonSocketClient } from "../src/modes/daemon/active-session-state.js";
import {
	buildSessionList,
	canonicalizeSessionPath,
	scheduledJobRegistrations,
	summaryForInactiveSession,
} from "../src/modes/daemon/daemon-session-list.js";

const tempDirs: string[] = [];

function makeTempDir(): string {
	const dir = mkdtempSync(join(tmpdir(), "pa-b1e-hierarchy-"));
	tempDirs.push(dir);
	return dir;
}

afterEach(() => {
	while (tempDirs.length > 0) {
		const dir = tempDirs.pop();
		if (dir) {
			rmSync(dir, { recursive: true, force: true });
		}
	}
});

function makeActiveState(options: {
	activeSessionId: string;
	sessionId: string;
	sessionFile?: string;
	cwd?: string;
	messages?: AgentMessage[];
}): ActiveSessionState {
	const clients = new Set<DaemonSocketClient>();
	return {
		activeSessionId: options.activeSessionId,
		clients,
		lastEventSequence: 0,
		runtime: {
			metadata: { kind: "top-level", createdAt: 1 },
			diagnostics: [],
			session: {
				thinkingLevel: "off",
				isStreaming: false,
				isCompacting: false,
				sessionFile: options.sessionFile,
				sessionId: options.sessionId,
				rlmDepth: 0,
				sessionName: `session ${options.activeSessionId}`,
				sessionManager: {
					getCwd: () => options.cwd ?? "/tmp/project",
					getHeader: () => ({ timestamp: "2026-05-01T00:00:00.000Z" }),
					getSessionDir: () => "/tmp/sessions",
					hasUserContent: () => true,
				},
				messages: options.messages ?? ([{ role: "user", content: "hi" }] as unknown as AgentMessage[]),
				getRlmChildSnapshots: () => [],
				getOwnUsageSummary: () => undefined,
				hasRunningRlmChildren: () => false,
				hasAcceptedPromptInFlight: false,
				unfinishedActionCount: 0,
				isSessionActive: false,
				getCurrentRecap: () => undefined,
				getSessionActionSnapshot: () => ({ queuedCount: 0, steering: [], followUps: [] }),
				state: {
					streamingMessage: undefined,
					pendingToolCalls: new Set(),
				},
			},
		},
	} as unknown as ActiveSessionState;
}

function makeSavedSession(overrides: Pick<SessionInfo, "path" | "id"> & Partial<SessionInfo>): SessionInfo {
	return {
		path: overrides.path,
		id: overrides.id,
		cwd: overrides.cwd ?? "/tmp/project",
		name: overrides.name,
		state: overrides.state,
		parentSessionPath: overrides.parentSessionPath,
		rlmDepth: overrides.rlmDepth ?? 0,
		created: new Date("2026-05-01T00:00:00.000Z"),
		modified: new Date("2026-05-02T00:00:00.000Z"),
		messageCount: overrides.messageCount ?? 2,
		firstMessage: "hello",
		allMessagesText: "hello world",
		agentStatus: overrides.agentStatus,
		usage: overrides.usage,
	};
}

function makeCronJob(
	overrides: Pick<AgentCronJob, "id" | "activeSessionId" | "sessionFile"> & Partial<AgentCronJob>,
): AgentCronJob {
	return {
		id: overrides.id,
		status: overrides.status ?? "active",
		source: overrides.source,
		activeSessionId: overrides.activeSessionId,
		sessionId: `session-${overrides.activeSessionId}`,
		sessionFile: overrides.sessionFile,
		cwd: "/tmp/project",
		prompt: "Check for follow-up work",
		schedule: { kind: "interval", expression: "every 5m", intervalMs: 300_000 },
		createdAt: "2026-05-01T00:00:00.000Z",
		updatedAt: "2026-05-01T00:00:00.000Z",
		nextRunAt: "2026-05-01T00:05:00.000Z",
		runCount: 0,
	};
}

describe("daemon-session-list symlink canonicalization and saved hierarchy", () => {
	it("canonicalizes symlinked session paths for existing and unflushed files", () => {
		const root = makeTempDir();
		const realPrimeDir = join(root, "local-share", "prime");
		const realSessionsDir = join(realPrimeDir, "agent", "sessions");
		mkdirSync(realSessionsDir, { recursive: true });

		const symlinkPrimeDir = join(root, "dot-prime");
		symlinkSync(realPrimeDir, symlinkPrimeDir);

		const realFile = join(realSessionsDir, "parent.jsonl");
		const symlinkFile = join(symlinkPrimeDir, "agent", "sessions", "parent.jsonl");
		writeFileSync(realFile, "{}\n", "utf-8");

		expect(canonicalizeSessionPath(symlinkFile)).toBe(realpathSync(realFile));

		// Even when the file has not flushed yet, ancestor realpath resolution matches.
		const realPending = join(realSessionsDir, "unflushed.jsonl");
		const symlinkPending = join(symlinkPrimeDir, "agent", "sessions", "unflushed.jsonl");
		expect(canonicalizeSessionPath(symlinkPending)).toBe(join(realpathSync(realSessionsDir), "unflushed.jsonl"));
		expect(canonicalizeSessionPath(realPending)).toBe(join(realpathSync(realSessionsDir), "unflushed.jsonl"));
	});

	it("merges active and saved sessions and matches scheduled jobs across symlink vs realpath", () => {
		const root = makeTempDir();
		const realPrimeDir = join(root, "real-prime");
		const realSessionsDir = join(realPrimeDir, "agent", "sessions");
		mkdirSync(realSessionsDir, { recursive: true });
		const symlinkPrimeDir = join(root, "symlink-prime");
		symlinkSync(realPrimeDir, symlinkPrimeDir);

		const realParentFile = join(realSessionsDir, "active-root.jsonl");
		const symlinkParentFile = join(symlinkPrimeDir, "agent", "sessions", "active-root.jsonl");
		const realCronFile = join(realSessionsDir, "inactive-cron.jsonl");
		const symlinkCronFile = join(symlinkPrimeDir, "agent", "sessions", "inactive-cron.jsonl");
		writeFileSync(realParentFile, "{}\n", "utf-8");
		writeFileSync(realCronFile, "{}\n", "utf-8");

		const activeParent = makeActiveState({
			activeSessionId: "act-root",
			sessionId: "01a2d11f-a4f9-771d-a917-c1e0991e37cf",
			sessionFile: realParentFile,
		});

		const savedParentViaSymlink = makeSavedSession({
			id: "01a2d11f-a4f9-771d-a917-c1e0991e37cf",
			path: symlinkParentFile,
		});
		const savedInactiveCron = makeSavedSession({
			id: "01a2d11f-a4f9-771d-a917-c1e0991e37d0",
			path: symlinkCronFile,
		});

		const jobs = [
			makeCronJob({
				id: "hb-1",
				activeSessionId: "stale-act-id",
				sessionFile: symlinkParentFile,
				source: "heartbeat",
			}),
			makeCronJob({
				id: "cron-1",
				activeSessionId: "stale-cron-act",
				sessionFile: realCronFile,
				source: "cron",
			}),
		];

		const registrations = scheduledJobRegistrations(jobs);
		expect(registrations.heartbeatSessionFiles.has(realpathSync(realParentFile))).toBe(true);
		expect(registrations.cronSessionFiles.has(realpathSync(realCronFile))).toBe(true);

		const entries = buildSessionList([activeParent], [savedParentViaSymlink, savedInactiveCron], jobs);
		expect(entries).toHaveLength(2);

		const parentEntry = entries.find((e) => e.sessionId === "01a2d11f-a4f9-771d-a917-c1e0991e37cf");
		expect(parentEntry).toBeDefined();
		expect(parentEntry?.activeSessionId).toBe("act-root");
		expect(parentEntry?.hasRegisteredHeartbeat).toBe(true);

		const cronEntry = entries.find((e) => e.sessionId === "01a2d11f-a4f9-771d-a917-c1e0991e37d0");
		expect(cronEntry).toBeDefined();
		expect(cronEntry?.activeSessionId).toBeUndefined();
		expect(cronEntry?.hasRegisteredCronJob).toBe(true);
	});

	it("populates parentSessionId on saved sessions across symlinked active and saved parents", () => {
		const root = makeTempDir();
		const realPrimeDir = join(root, "real-prime");
		const realSessionsDir = join(realPrimeDir, "agent", "sessions");
		const realArtifactsDir = join(realPrimeDir, "agent", "session-artifacts", "sub");
		mkdirSync(realSessionsDir, { recursive: true });
		mkdirSync(realArtifactsDir, { recursive: true });

		const symlinkPrimeDir = join(root, "symlink-prime");
		symlinkSync(realPrimeDir, symlinkPrimeDir);

		const activeParentReal = join(realSessionsDir, "active-parent.jsonl");
		const activeParentSymlink = join(symlinkPrimeDir, "agent", "sessions", "active-parent.jsonl");
		const savedChildOfActive = join(realArtifactsDir, "child-of-active.jsonl");

		const savedRootSymlink = join(symlinkPrimeDir, "agent", "sessions", "saved-root.jsonl");
		const savedRootReal = join(realSessionsDir, "saved-root.jsonl");
		const savedChildOfSaved = join(realArtifactsDir, "child-of-saved.jsonl");
		const savedGrandchild = join(realArtifactsDir, "grandchild.jsonl");
		const savedOrphan = join(realArtifactsDir, "orphan.jsonl");

		for (const f of [
			activeParentReal,
			savedChildOfActive,
			savedRootReal,
			savedChildOfSaved,
			savedGrandchild,
			savedOrphan,
		]) {
			writeFileSync(f, "{}\n", "utf-8");
		}

		// Active parent is NOT present in savedSessions (only in activeSessions), using symlink path;
		// saved child records realpath as parentSessionPath.
		const activeParent = makeActiveState({
			activeSessionId: "act-parent",
			sessionId: "sid-active-parent",
			sessionFile: activeParentSymlink,
		});

		const entries = buildSessionList(
			[activeParent],
			[
				makeSavedSession({
					id: "sid-child-of-active",
					path: savedChildOfActive,
					parentSessionPath: activeParentReal,
					rlmDepth: 1,
				}),
				makeSavedSession({
					id: "sid-saved-root",
					path: savedRootSymlink,
					rlmDepth: 0,
				}),
				makeSavedSession({
					id: "sid-child-of-saved",
					path: savedChildOfSaved,
					parentSessionPath: savedRootReal,
					rlmDepth: 1,
				}),
				makeSavedSession({
					id: "sid-grandchild",
					path: savedGrandchild,
					parentSessionPath: join(symlinkPrimeDir, "agent", "session-artifacts", "sub", "child-of-saved.jsonl"),
					rlmDepth: 2,
				}),
				makeSavedSession({
					id: "sid-orphan",
					path: savedOrphan,
					parentSessionPath: join(realSessionsDir, "missing-parent.jsonl"),
					rlmDepth: 1,
				}),
			],
		);

		const childOfActive = entries.find((e) => e.id === "sid-child-of-active");
		expect(childOfActive?.parentSessionId).toBe("sid-active-parent");
		expect(childOfActive?.parentSessionPath).toBe(activeParentReal);

		const childOfSaved = entries.find((e) => e.id === "sid-child-of-saved");
		expect(childOfSaved?.parentSessionId).toBe("sid-saved-root");
		expect(childOfSaved?.parentSessionPath).toBe(savedRootReal);

		const grandchild = entries.find((e) => e.id === "sid-grandchild");
		expect(grandchild?.parentSessionId).toBe("sid-child-of-saved");
		expect(grandchild?.parentSessionPath).toContain("child-of-saved.jsonl");

		const orphan = entries.find((e) => e.id === "sid-orphan");
		expect(orphan?.parentSessionId).toBeUndefined();
		expect(orphan?.parentSessionPath).toBe(join(realSessionsDir, "missing-parent.jsonl"));
	});

	it("does not emit self-parenting parentSessionId and preserves explicit summaryForInactiveSession parentSessionId", () => {
		const root = makeTempDir();
		const selfFile = join(root, "self.jsonl");
		writeFileSync(selfFile, "{}\n", "utf-8");

		const entries = buildSessionList(
			[],
			[
				makeSavedSession({
					id: "sid-self",
					path: selfFile,
					parentSessionPath: selfFile,
				}),
			],
		);
		expect(entries).toHaveLength(1);
		expect(entries[0]?.parentSessionId).toBeUndefined();

		const explicit = summaryForInactiveSession(
			makeSavedSession({
				id: "sid-child",
				path: join(root, "child.jsonl"),
				parentSessionPath: selfFile,
			}),
			false,
			false,
			"sid-parent-explicit",
		);
		expect(explicit.parentSessionId).toBe("sid-parent-explicit");
		expect(explicit.parentSessionPath).toBe(selfFile);
	});
});
