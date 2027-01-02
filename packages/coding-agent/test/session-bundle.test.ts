import { execFileSync } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
	parseExportCommandArgs,
	parseImportCommandArgs,
	runExportCommand,
	runImportCommand,
} from "../src/cli/session-bundle-command.js";
import { ENV_AGENT_DIR } from "../src/config.js";
import {
	createTarGzArchive,
	exportSessionBundle,
	extractTarGzArchive,
	importSessionBundle,
	isSessionBundleFile,
	SESSION_BUNDLE_EXTENSION,
	SESSION_BUNDLE_FORMAT_VERSION,
	type SessionBundleManifest,
} from "../src/core/session-bundle.js";
import {
	CURRENT_SESSION_VERSION,
	getSessionArtifactPath,
	getSessionArtifactPathForFile,
	parseSessionEntries,
	readSessionInfo,
	SessionManager,
} from "../src/core/session-manager.js";
import { parseExportSlashCommandOptions, parseImportSlashCommandOptions } from "../src/core/slash-commands.js";
import { DaemonClient } from "../src/modes/daemon/daemon-client.js";
import { AgentDaemon } from "../src/modes/daemon/daemon-mode.js";
import {
	DAEMON_COMMAND_COMPATIBILITY,
	DAEMON_COMMAND_PLANE,
	DAEMON_DEFAULT_SERVER_CAPABILITIES,
	DAEMON_SCHEMA_ID,
	DAEMON_SCHEMA_REVISION,
	isSessionPlaneDaemonCommand,
} from "../src/modes/daemon/daemon-protocol.js";
import { RlmSpawnLedger, withPassiveRlmDescendantInfos } from "../src/modes/daemon/rlm-ledger.js";
import { captureEnv, VITEST_SESSION_DIR_ENV_VARS } from "./vitest-global-setup.js";

const tempDirs: string[] = [];
let restoreEnv: (() => void) | undefined;

beforeEach(() => {
	restoreEnv = captureEnv(VITEST_SESSION_DIR_ENV_VARS);
});

afterEach(() => {
	restoreEnv?.();
	while (tempDirs.length > 0) {
		const dir = tempDirs.pop()!;
		rmSync(dir, { recursive: true, force: true });
	}
});

function createTempDir(prefix = "prime-bundle-test-"): string {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), prefix)));
	tempDirs.push(dir);
	return dir;
}

function makeRawUstarBlock(options: { name: string; typeflag: string; size?: number; linkname?: string }): Buffer {
	const header = Buffer.alloc(512, 0);
	Buffer.from(options.name, "utf8").copy(header, 0, 0, Math.min(Buffer.byteLength(options.name, "utf8"), 100));
	Buffer.from("0000644\0", "ascii").copy(header, 100);
	Buffer.from("0000000\0", "ascii").copy(header, 108);
	Buffer.from("0000000\0", "ascii").copy(header, 116);
	const sizeOctal = `${(options.size ?? 0).toString(8).padStart(11, "0")}\0`;
	Buffer.from(sizeOctal, "ascii").copy(header, 124);
	Buffer.from("00000000000\0", "ascii").copy(header, 136);
	header.fill(0x20, 148, 156);
	header[156] = options.typeflag.charCodeAt(0);
	if (options.linkname) {
		Buffer.from(options.linkname, "utf8").copy(
			header,
			157,
			0,
			Math.min(Buffer.byteLength(options.linkname, "utf8"), 100),
		);
	}
	Buffer.from("ustar\0", "ascii").copy(header, 257);
	Buffer.from("00", "ascii").copy(header, 263);
	let sum = 0;
	for (let i = 0; i < 512; i++) sum += header[i]!;
	Buffer.from(`${sum.toString(8).padStart(6, "0")}\0 `, "ascii").copy(header, 148);
	return header;
}

function writeRawTarGz(outputPath: string, chunks: Buffer[]): void {
	const eof = Buffer.alloc(1024, 0);
	const tar = Buffer.concat([...chunks, eof]);
	writeFileSync(outputPath, gzipSync(tar));
}

function createRichFixtureMachineA(): {
	agentDir: string;
	sessionsDir: string;
	projectCwd: string;
	rootId: string;
	rootFile: string;
	rootArtifactDir: string;
	childAId: string;
	childAFile: string;
	childBId: string;
	childBFile: string;
} {
	const machineA = createTempDir("prime-machine-a-");
	const agentDir = join(machineA, "agent");
	const sessionsDir = join(agentDir, "sessions");
	const projectCwd = join(machineA, "project-a");
	mkdirSync(sessionsDir, { recursive: true });
	mkdirSync(projectCwd, { recursive: true });

	// Secret & global files that must NEVER be exported
	writeFileSync(join(agentDir, "auth.json"), JSON.stringify({ apiKey: "sk-super-secret-token" }), "utf8");
	writeFileSync(join(agentDir, "models.json"), JSON.stringify({ models: ["secret"] }), "utf8");
	writeFileSync(join(agentDir, "settings.json"), JSON.stringify({ theme: "dark" }), "utf8");
	mkdirSync(join(agentDir, "harness"), { recursive: true });
	writeFileSync(
		join(agentDir, "harness", "harness_state.json"),
		JSON.stringify({ memories: [{ id: "global-secret" }] }),
		"utf8",
	);

	const rootId = "0195a000-0000-7000-8000-000000000001";
	const childAId = "0195a000-0000-7000-8000-00000000000a";
	const childBId = "0195a000-0000-7000-8000-00000000000b";

	const rootFile = join(sessionsDir, `${rootId}.jsonl`);
	const rootArtifactDir = getSessionArtifactPath(sessionsDir, rootId);
	mkdirSync(rootArtifactDir, { recursive: true });

	const inlineImageBase64 = Buffer.from("fake-png-binary-payload-12345").toString("base64");
	const rootLines = [
		JSON.stringify({
			type: "session",
			version: CURRENT_SESSION_VERSION,
			id: rootId,
			timestamp: "2026-06-01T10:00:00.000Z",
			cwd: projectCwd,
			parentSession: "/nonexistent/external-fork-parent.jsonl",
			git: { branch: "feature-a", commit: "deadbeef" },
		}),
		JSON.stringify({
			type: "model_change",
			id: "m1",
			parentId: null,
			timestamp: "2026-06-01T10:00:01.000Z",
			provider: "anthropic",
			modelId: "claude-sonnet-4-5",
		}),
		JSON.stringify({
			type: "git_state",
			id: "g1",
			parentId: "m1",
			timestamp: "2026-06-01T10:00:02.000Z",
			git: { branch: "feature-a", dirty: true },
		}),
		JSON.stringify({
			type: "message",
			id: "u1",
			parentId: "g1",
			timestamp: "2026-06-01T10:00:03.000Z",
			message: {
				role: "user",
				content: [
					{ type: "text", text: "Inspect this screenshot" },
					{ type: "image", data: inlineImageBase64, mimeType: "image/png" },
				],
				timestamp: 1780308003000,
			},
		}),
		JSON.stringify({
			type: "message",
			id: "a1",
			parentId: "u1",
			timestamp: "2026-06-01T10:00:04.000Z",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "Main branch answer" }],
				api: "anthropic-messages",
				provider: "anthropic",
				model: "claude-sonnet-4-5",
				usage: {
					input: 100,
					output: 20,
					cacheRead: 0,
					cacheWrite: 0,
					totalTokens: 120,
					cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
				},
				stopReason: "stop",
				timestamp: 1780308004000,
			},
		}),
		// Side branch off u1 (must be preserved in raw JSONL, NOT linearized away!)
		JSON.stringify({
			type: "message",
			id: "a1-alt",
			parentId: "u1",
			timestamp: "2026-06-01T10:00:05.000Z",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "Alternative branch answer" }],
				api: "anthropic-messages",
				provider: "anthropic",
				model: "claude-sonnet-4-5",
				usage: {
					input: 80,
					output: 15,
					cacheRead: 0,
					cacheWrite: 0,
					totalTokens: 95,
					cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
				},
				stopReason: "stop",
				timestamp: 1780308005000,
			},
		}),
		JSON.stringify({
			type: "label",
			id: "lbl1",
			parentId: "a1",
			timestamp: "2026-06-01T10:00:06.000Z",
			targetId: "a1",
			label: "checkpoint-alpha",
		}),
		JSON.stringify({
			type: "compaction",
			id: "cmp1",
			parentId: "lbl1",
			timestamp: "2026-06-01T10:00:07.000Z",
			summary: "Compacted earlier messages",
			firstKeptEntryId: "a1",
			tokensBefore: 12000,
		}),
		JSON.stringify({
			type: "custom",
			id: "goal1",
			parentId: "cmp1",
			timestamp: "2026-06-01T10:00:08.000Z",
			customType: "thread_goal_state",
			data: { active: true, objective: "Ship session bundles" },
		}),
		JSON.stringify({
			type: "session_info",
			id: "info1",
			parentId: "goal1",
			timestamp: "2026-06-01T10:00:09.000Z",
			name: "Cross-Machine Mission",
		}),
	];
	writeFileSync(rootFile, `${rootLines.join("\n")}\n`, "utf8");

	// Root local artifacts
	mkdirSync(join(rootArtifactDir, "harness"), { recursive: true });
	writeFileSync(
		join(rootArtifactDir, "harness", "harness_state.json"),
		JSON.stringify({ version: 1, memories: [{ id: "local-mem-1", content: "local insight" }] }),
		"utf8",
	);
	writeFileSync(
		join(rootArtifactDir, "semantic-edges.jsonl"),
		`${[
			JSON.stringify({ type: "session_registered", session_id: rootId }),
			JSON.stringify({ type: "request_started", request_id: "req-1", session_id: rootId }),
			JSON.stringify({
				type: "child_returned",
				session_id: rootId,
				child_session_id: childAId,
				request_id: "req-a1",
			}),
		].join("\n")}\n`,
		"utf8",
	);
	writeFileSync(
		join(rootArtifactDir, "scheduled-jobs.json"),
		JSON.stringify({
			jobs: [
				{
					id: "job-root-active",
					status: "active",
					source: "heartbeat",
					activeSessionId: rootId,
					sessionId: rootId,
					sessionFile: rootFile,
					cwd: projectCwd,
					prompt: "Check CI",
					schedule: { kind: "interval", expression: "every 5m", intervalMs: 300000 },
					createdAt: "2026-06-01T10:00:00.000Z",
					updatedAt: "2026-06-01T10:00:00.000Z",
					nextRunAt: "2026-06-01T10:05:00.000Z",
					runCount: 2,
				},
				{
					id: "job-root-completed",
					status: "completed",
					source: "cron",
					activeSessionId: rootId,
					sessionId: rootId,
					sessionFile: rootFile,
					cwd: projectCwd,
					prompt: "One-shot done",
					schedule: { kind: "once", expression: "in 1m" },
					createdAt: "2026-06-01T10:00:00.000Z",
					updatedAt: "2026-06-01T10:01:00.000Z",
					runCount: 1,
				},
			],
			dispatches: [
				{
					id: "d1",
					jobId: "job-root-active",
					claimedAt: "2026-06-01T10:00:00.000Z",
					scheduledFor: "2026-06-01T10:05:00.000Z",
				},
			],
		}),
		"utf8",
	);
	// Ephemeral & sensitive artifacts that must be excluded (or opt-in for kernel state)
	writeFileSync(join(rootArtifactDir, "kernel-stderr.log"), "noisy kernel stderr\n", "utf8");
	writeFileSync(join(rootArtifactDir, "scratch.tmp"), "temp file", "utf8");
	writeFileSync(join(rootArtifactDir, "scheduled-jobs.json.lock"), "lock", "utf8");
	writeFileSync(join(rootArtifactDir, "rlm-subagents.jsonl"), '{"type":"rlm_subagent"}\n', "utf8");
	writeFileSync(join(rootArtifactDir, "kernel-state.dill"), Buffer.from([0x80, 0x04, 0x95, 0x11, 0x22, 0x33]));
	writeFileSync(join(rootArtifactDir, "kernel-state.json"), JSON.stringify({ variables: ["x", "df"] }), "utf8");

	// Depth-1 subagent: sub-a
	const subADir = join(rootArtifactDir, "sub-a");
	mkdirSync(subADir, { recursive: true });
	const childAFile = join(subADir, `${childAId}.jsonl`);
	writeFileSync(
		childAFile,
		`${[
			JSON.stringify({
				type: "session",
				version: CURRENT_SESSION_VERSION,
				id: childAId,
				timestamp: "2026-06-01T10:01:00.000Z",
				cwd: projectCwd,
				parentSession: rootFile,
				rlmDepth: 1,
			}),
			JSON.stringify({
				type: "git_state",
				id: "ga1",
				parentId: null,
				timestamp: "2026-06-01T10:01:01.000Z",
				git: { branch: "feature-a" },
			}),
			JSON.stringify({
				type: "message",
				id: "ua1",
				parentId: "ga1",
				timestamp: "2026-06-01T10:01:02.000Z",
				message: { role: "user", content: "Subagent A task", timestamp: 1780308062000 },
			}),
			JSON.stringify({
				type: "session_info",
				id: "ia1",
				parentId: "ua1",
				timestamp: "2026-06-01T10:01:03.000Z",
				name: "worker-a",
			}),
		].join("\n")}\n`,
		"utf8",
	);
	writeFileSync(
		join(subADir, "rlm-subagent.json"),
		`${JSON.stringify({
			type: "rlm_subagent",
			childId: "a",
			sessionName: "worker-a",
			sessionDir: subADir,
			sessionFile: childAFile,
			status: "completed",
			createdAt: 1780308060000,
			updatedAt: "2026-06-01T10:02:00.000Z",
		})}\n`,
		"utf8",
	);
	writeFileSync(
		join(subADir, "semantic-edges.jsonl"),
		`${[
			JSON.stringify({ type: "session_registered", session_id: childAId, parent_session_id: rootId }),
			JSON.stringify({
				type: "child_returned",
				session_id: childAId,
				child_session_id: childBId,
				request_id: "req-b1",
			}),
		].join("\n")}\n`,
		"utf8",
	);
	// Nested child A session-artifacts/<childAId>/
	const childAArtifactDir = getSessionArtifactPathForFile(childAFile, childAId);
	mkdirSync(join(childAArtifactDir, "harness"), { recursive: true });
	writeFileSync(
		join(childAArtifactDir, "harness", "harness_state.json"),
		JSON.stringify({ version: 1, memories: [{ id: "child-a-mem" }] }),
		"utf8",
	);
	writeFileSync(join(childAArtifactDir, "notes.txt"), "non-ephemeral child A note", "utf8");
	writeFileSync(join(childAArtifactDir, "kernel-stderr.log"), "excluded child stderr", "utf8");
	writeFileSync(join(childAArtifactDir, "kernel-state.dill"), Buffer.from([0x80, 0x04, 0xaa, 0xbb]));
	writeFileSync(
		join(childAArtifactDir, "scheduled-jobs.json"),
		JSON.stringify({
			jobs: [
				{
					id: "job-child-a",
					status: "active",
					source: "rlm_heartbeat",
					activeSessionId: childAId,
					sessionId: childAId,
					sessionFile: childAFile,
					cwd: projectCwd,
					prompt: "Poll worker A",
					schedule: { kind: "interval", expression: "every 2m", intervalMs: 120000 },
					createdAt: "2026-06-01T10:01:00.000Z",
					updatedAt: "2026-06-01T10:01:00.000Z",
					nextRunAt: "2026-06-01T10:03:00.000Z",
					runCount: 0,
				},
			],
			dispatches: [],
		}),
		"utf8",
	);

	// Depth-2 subagent: sub-a/sub-b
	const subBDir = join(subADir, "sub-b");
	mkdirSync(subBDir, { recursive: true });
	const childBFile = join(subBDir, `${childBId}.jsonl`);
	writeFileSync(
		childBFile,
		`${[
			JSON.stringify({
				type: "session",
				version: CURRENT_SESSION_VERSION,
				id: childBId,
				timestamp: "2026-06-01T10:02:00.000Z",
				cwd: projectCwd,
				parentSession: childAFile,
				rlmDepth: 2,
			}),
			JSON.stringify({
				type: "message",
				id: "ub1",
				parentId: null,
				timestamp: "2026-06-01T10:02:01.000Z",
				message: { role: "user", content: "Grandchild B task", timestamp: 1780308121000 },
			}),
			JSON.stringify({
				type: "session_info",
				id: "ib1",
				parentId: "ub1",
				timestamp: "2026-06-01T10:02:02.000Z",
				name: "worker-b",
			}),
		].join("\n")}\n`,
		"utf8",
	);
	writeFileSync(
		join(subBDir, "rlm-subagent.json"),
		`${JSON.stringify({
			type: "rlm_subagent",
			childId: "b",
			sessionName: "worker-b",
			sessionDir: subBDir,
			sessionFile: childBFile,
			status: "completed",
			createdAt: 1780308120000,
			updatedAt: "2026-06-01T10:03:00.000Z",
		})}\n`,
		"utf8",
	);
	writeFileSync(
		join(subBDir, "semantic-edges.jsonl"),
		`${JSON.stringify({ type: "session_registered", session_id: childBId, parent_session_id: childAId })}\n`,
		"utf8",
	);
	const childBArtifactDir = getSessionArtifactPathForFile(childBFile, childBId);
	mkdirSync(childBArtifactDir, { recursive: true });
	writeFileSync(join(childBArtifactDir, "grandchild-note.txt"), "grandchild artifact", "utf8");

	return {
		agentDir,
		sessionsDir,
		projectCwd,
		rootId,
		rootFile,
		rootArtifactDir,
		childAId,
		childAFile,
		childBId,
		childBFile,
	};
}

describe("session-bundle: tar USTAR + PAX round-trip", () => {
	it("round-trips long paths (>120 chars), UTF-8 names, binary files, and large payloads", async () => {
		const dir = createTempDir("prime-tar-test-");
		const archivePath = join(dir, `roundtrip${SESSION_BUNDLE_EXTENSION}`);
		const outDir = join(dir, "extracted");

		const longPath = `deep/${"segment-".repeat(18)}very-long-filename-exceeding-100-bytes.txt`;
		expect(Buffer.byteLength(longPath, "utf8")).toBeGreaterThan(120);
		const utf8Path = "unicode/会话-日本語-🚀-résumé.json";
		const binaryPayload = randomBytes(65_537);
		const largePayload = Buffer.alloc(2 * 1024 * 1024, 0x5a);
		largePayload.write("TAIL-SENTINEL", largePayload.length - 13, "ascii");

		await createTarGzArchive(archivePath, [
			{ archivePath: "plain.txt", content: Buffer.from("hello world", "utf8") },
			{ archivePath: longPath, content: Buffer.from("long path payload", "utf8") },
			{ archivePath: utf8Path, content: Buffer.from('{"ok":true}', "utf8") },
			{ archivePath: "bin/blob.bin", content: binaryPayload },
			{ archivePath: "large/big.dat", content: largePayload },
			{ archivePath: "empty.txt", content: Buffer.alloc(0) },
		]);

		const extracted = await extractTarGzArchive(archivePath, outDir);
		expect(extracted.size).toBe(6);
		expect(readFileSync(extracted.get("plain.txt")!.diskPath, "utf8")).toBe("hello world");
		expect(readFileSync(extracted.get(longPath)!.diskPath, "utf8")).toBe("long path payload");
		expect(readFileSync(extracted.get(utf8Path)!.diskPath, "utf8")).toBe('{"ok":true}');
		expect(readFileSync(extracted.get("bin/blob.bin")!.diskPath).equals(binaryPayload)).toBe(true);
		expect(readFileSync(extracted.get("large/big.dat")!.diskPath).equals(largePayload)).toBe(true);
		expect(extracted.get("empty.txt")!.size).toBe(0);

		// Verify standard system `tar -tzf` can inspect the archive when available
		try {
			const tarList = execFileSync("tar", ["-tzf", basename(archivePath)], {
				cwd: dirname(archivePath),
				encoding: "utf8",
			});
			expect(tarList).toContain("plain.txt");
			expect(tarList).toContain("large/big.dat");
		} catch {
			// Skip external tar binary assertion if `tar` is unavailable
		}
	});
});

describe("session-bundle: full cross-machine export -> import round-trip", () => {
	it("preserves branches, labels, compactions, inline images, harness state, remaps semantic-edges, pauses scheduled jobs, rewrites multi-depth subagents and registers RlmSpawnLedger", async () => {
		const fixture = createRichFixtureMachineA();
		// Register Machine A edges in Machine A's RlmSpawnLedger too
		const ledgerA = new RlmSpawnLedger(fixture.agentDir, fixture.sessionsDir);
		await ledgerA.appendSpawn({
			childId: "a",
			parent: fixture.rootFile,
			child: fixture.childAFile,
			depth: 1,
			name: "worker-a",
		});
		await ledgerA.appendSpawn({
			childId: "b",
			parent: fixture.childAFile,
			child: fixture.childBFile,
			depth: 2,
			name: "worker-b",
		});
		await ledgerA.flush();

		const bundleDir = createTempDir("prime-bundle-out-");
		const bundlePath = join(bundleDir, `mission${SESSION_BUNDLE_EXTENSION}`);

		const exported = await exportSessionBundle({
			sessionPath: fixture.rootFile,
			outputPath: bundlePath,
		});
		expect(exported.outputPath).toBe(resolve(bundlePath));
		expect(exported.rootSessionId).toBe(fixture.rootId);
		expect(exported.sessionName).toBe("Cross-Machine Mission");
		expect(exported.subagentCount).toBe(2);
		expect(exported.includesKernelState).toBe(false);
		expect(exported.warnings).toEqual([]);

		// Inspect archive contents & secret hygiene
		const inspectDir = createTempDir("prime-inspect-");
		const archiveFiles = await extractTarGzArchive(bundlePath, inspectDir);
		const manifest = JSON.parse(
			readFileSync(archiveFiles.get("manifest.json")!.diskPath, "utf8"),
		) as SessionBundleManifest;
		expect(manifest.formatVersion).toBe(SESSION_BUNDLE_FORMAT_VERSION);
		expect(manifest.lastModel).toEqual({ provider: "anthropic", modelId: "claude-sonnet-4-5" });
		expect(manifest.subagentEdges.map((e) => [e.childId, e.depth, e.name])).toEqual([
			["a", 1, "worker-a"],
			["b", 2, "worker-b"],
		]);

		// Secret hygiene: NO secrets, NO global harness, NO ephemeral files, NO kernel state by default
		const archivedPaths = [...archiveFiles.keys()];
		expect(archivedPaths.some((p) => p.includes("auth.json"))).toBe(false);
		expect(archivedPaths.some((p) => p.includes("models.json"))).toBe(false);
		expect(archivedPaths.some((p) => p.includes("settings.json"))).toBe(false);
		expect(archivedPaths.some((p) => p.includes("kernel-stderr.log"))).toBe(false);
		expect(archivedPaths.some((p) => p.endsWith(".tmp"))).toBe(false);
		expect(archivedPaths.some((p) => p.endsWith(".lock"))).toBe(false);
		expect(archivedPaths.some((p) => p.includes("rlm-subagents.jsonl"))).toBe(false);
		expect(archivedPaths.some((p) => p.includes("kernel-state.dill"))).toBe(false);
		expect(archivedPaths.some((p) => p.includes("kernel-state.json"))).toBe(false);
		expect(readFileSync(archiveFiles.get("artifacts/harness/harness_state.json")!.diskPath, "utf8")).not.toContain(
			"global-secret",
		);

		// Import onto clean Machine B with a different working directory
		const machineB = createTempDir("prime-machine-b-");
		const agentDirB = join(machineB, "agent");
		const sessionsDirB = join(agentDirB, "sessions");
		const projectCwdB = join(machineB, "project-b");
		mkdirSync(projectCwdB, { recursive: true });

		const imported = await importSessionBundle({
			inputPath: bundlePath,
			agentDir: agentDirB,
			cwdOverride: projectCwdB,
		});

		expect(imported.sessionId).not.toBe(fixture.rootId);
		expect(imported.cwd).toBe(resolve(projectCwdB));
		expect(imported.sessionName).toBe("Cross-Machine Mission");
		expect(imported.subagentCount).toBe(2);
		expect(imported.restoredKernelState).toBe(false);
		expect(imported.warnings.some((w) => w.includes("Paused 2 active scheduled job"))).toBe(true);

		// 1. Verify raw JSONL tree preserved (both branches, label, compaction, custom goal, inline image) & git_state stripped
		const importedRootEntries = parseSessionEntries(readFileSync(imported.sessionPath, "utf8"));
		const rootHeader = importedRootEntries[0] as {
			type: string;
			id: string;
			cwd: string;
			parentSession?: string;
			git?: unknown;
		};
		expect(rootHeader.type).toBe("session");
		expect(rootHeader.id).toBe(imported.sessionId);
		expect(rootHeader.cwd).toBe(resolve(projectCwdB));
		expect(rootHeader.parentSession).toBeUndefined();
		expect(rootHeader.git).toBeUndefined();
		expect(importedRootEntries.some((e) => e.type === "git_state")).toBe(false);

		// u1 must be re-linked directly to m1 after g1 (git_state) was stripped
		const u1Entry = importedRootEntries.find((e) => e.type === "message" && e.id === "u1") as {
			parentId: string | null;
			message: { content: Array<{ type: string; data?: string }> };
		};
		expect(u1Entry.parentId).toBe("m1");
		expect(u1Entry.message.content[1]?.type).toBe("image");
		expect(Buffer.from(u1Entry.message.content[1]!.data!, "base64").toString("utf8")).toBe(
			"fake-png-binary-payload-12345",
		);
		// Both branches preserved
		expect(importedRootEntries.some((e) => e.type === "message" && e.id === "a1")).toBe(true);
		expect(importedRootEntries.some((e) => e.type === "message" && e.id === "a1-alt")).toBe(true);
		// Label, compaction, custom goal preserved
		expect(importedRootEntries.some((e) => e.type === "label" && e.id === "lbl1")).toBe(true);
		expect(importedRootEntries.some((e) => e.type === "compaction" && e.id === "cmp1")).toBe(true);
		expect(importedRootEntries.some((e) => e.type === "custom" && e.id === "goal1")).toBe(true);

		// 2. Verify local harness state preserved
		const artifactDirB = getSessionArtifactPath(sessionsDirB, imported.sessionId);
		expect(JSON.parse(readFileSync(join(artifactDirB, "harness", "harness_state.json"), "utf8"))).toEqual({
			version: 1,
			memories: [{ id: "local-mem-1", content: "local insight" }],
		});

		// 3. Verify RlmSpawnLedger + withPassiveRlmDescendantInfos discovers BOTH depth-1 and depth-2 subagents!
		const savedOnB = await SessionManager.listAll(undefined, sessionsDirB);
		expect(savedOnB).toHaveLength(1);
		const ledgerB = new RlmSpawnLedger(agentDirB, sessionsDirB);
		const allDiscovered = await withPassiveRlmDescendantInfos(savedOnB, ledgerB);
		expect(allDiscovered).toHaveLength(3);

		const discoveredA = allDiscovered.find((s) => s.rlmDepth === 1)!;
		const discoveredB = allDiscovered.find((s) => s.rlmDepth === 2)!;
		expect(discoveredA).toBeDefined();
		expect(discoveredB).toBeDefined();
		expect(discoveredA.id).not.toBe(fixture.childAId);
		expect(discoveredB.id).not.toBe(fixture.childBId);
		expect(discoveredA.cwd).toBe(resolve(projectCwdB));
		expect(discoveredB.cwd).toBe(resolve(projectCwdB));
		expect(discoveredA.name).toBe("worker-a");
		expect(discoveredB.name).toBe("worker-b");
		expect(resolve(discoveredA.parentSessionPath!)).toBe(resolve(imported.sessionPath));
		expect(resolve(discoveredB.parentSessionPath!)).toBe(resolve(discoveredA.path));

		// Verify child A git_state was stripped and parentSession rewritten
		const childAEntries = parseSessionEntries(readFileSync(discoveredA.path, "utf8"));
		expect(childAEntries.some((e) => e.type === "git_state")).toBe(false);
		const ua1 = childAEntries.find((e) => e.type === "message" && e.id === "ua1") as { parentId: string | null };
		expect(ua1.parentId).toBeNull();

		// 4. Verify rlm-subagent.json paths rewritten on Machine B
		const subADisplay = JSON.parse(readFileSync(join(artifactDirB, "sub-a", "rlm-subagent.json"), "utf8"));
		expect(resolve(subADisplay.sessionDir)).toBe(resolve(join(artifactDirB, "sub-a")));
		expect(resolve(subADisplay.sessionFile)).toBe(resolve(discoveredA.path));

		const subBDisplay = JSON.parse(readFileSync(join(artifactDirB, "sub-a", "sub-b", "rlm-subagent.json"), "utf8"));
		expect(resolve(subBDisplay.sessionDir)).toBe(resolve(join(artifactDirB, "sub-a", "sub-b")));
		expect(resolve(subBDisplay.sessionFile)).toBe(resolve(discoveredB.path));

		// 5. Verify nested session-artifacts/<childId>/ directories were renamed to new child UUIDs
		const newChildAArtifactDir = getSessionArtifactPathForFile(discoveredA.path, discoveredA.id);
		expect(existsSync(join(newChildAArtifactDir, "harness", "harness_state.json"))).toBe(true);
		expect(readFileSync(join(newChildAArtifactDir, "notes.txt"), "utf8")).toBe("non-ephemeral child A note");
		expect(existsSync(join(newChildAArtifactDir, "kernel-stderr.log"))).toBe(false);

		const newChildBArtifactDir = getSessionArtifactPathForFile(discoveredB.path, discoveredB.id);
		expect(readFileSync(join(newChildBArtifactDir, "grandchild-note.txt"), "utf8")).toBe("grandchild artifact");

		// 6. Verify semantic-edges.jsonl remapped at root, sub-a, and sub-a/sub-b
		const rootSemantic = readFileSync(join(artifactDirB, "semantic-edges.jsonl"), "utf8")
			.trim()
			.split("\n")
			.map((l) => JSON.parse(l));
		expect(rootSemantic[0].session_id).toBe(imported.sessionId);
		expect(rootSemantic[2].session_id).toBe(imported.sessionId);
		expect(rootSemantic[2].child_session_id).toBe(discoveredA.id);

		const subASemantic = readFileSync(join(artifactDirB, "sub-a", "semantic-edges.jsonl"), "utf8")
			.trim()
			.split("\n")
			.map((l) => JSON.parse(l));
		expect(subASemantic[0].session_id).toBe(discoveredA.id);
		expect(subASemantic[0].parent_session_id).toBe(imported.sessionId);
		expect(subASemantic[1].child_session_id).toBe(discoveredB.id);

		const subBSemantic = readFileSync(join(artifactDirB, "sub-a", "sub-b", "semantic-edges.jsonl"), "utf8")
			.trim()
			.split("\n")
			.map((l) => JSON.parse(l));
		expect(subBSemantic[0].session_id).toBe(discoveredB.id);
		expect(subBSemantic[0].parent_session_id).toBe(discoveredA.id);

		// 7. Verify scheduled-jobs.json remapped & active jobs paused with nextRunAt cleared
		const rootJobsDoc = JSON.parse(readFileSync(join(artifactDirB, "scheduled-jobs.json"), "utf8"));
		expect(rootJobsDoc.dispatches).toEqual([]);
		expect(rootJobsDoc.jobs[0].status).toBe("paused");
		expect(rootJobsDoc.jobs[0].nextRunAt).toBeUndefined();
		expect(rootJobsDoc.jobs[0].sessionId).toBe(imported.sessionId);
		expect(rootJobsDoc.jobs[0].activeSessionId).toBe(imported.sessionId);
		expect(resolve(rootJobsDoc.jobs[0].sessionFile)).toBe(resolve(imported.sessionPath));
		expect(rootJobsDoc.jobs[0].cwd).toBe(resolve(projectCwdB));
		expect(rootJobsDoc.jobs[1].status).toBe("completed");

		const childAJobsDoc = JSON.parse(readFileSync(join(newChildAArtifactDir, "scheduled-jobs.json"), "utf8"));
		expect(childAJobsDoc.jobs[0].status).toBe("paused");
		expect(childAJobsDoc.jobs[0].nextRunAt).toBeUndefined();
		expect(childAJobsDoc.jobs[0].sessionId).toBe(discoveredA.id);
		expect(resolve(childAJobsDoc.jobs[0].sessionFile)).toBe(resolve(discoveredA.path));
		expect(childAJobsDoc.jobs[0].cwd).toBe(resolve(projectCwdB));
	});
});

describe("session-bundle: kernel state opt-in, cwd rewriting, and ID policies", () => {
	it("requires opt-in on BOTH export and import for kernel-state.dill and warns across platforms", async () => {
		const fixture = createRichFixtureMachineA();
		const outDir = createTempDir("prime-kernel-opt-");
		const bundlePath = join(outDir, `with-kernel${SESSION_BUNDLE_EXTENSION}`);

		const exported = await exportSessionBundle({
			sessionPath: fixture.rootFile,
			outputPath: bundlePath,
			includeKernelState: true,
		});
		expect(exported.includesKernelState).toBe(true);
		expect(exported.warnings.some((w) => w.toLowerCase().includes("pickle"))).toBe(true);

		// Import WITHOUT includeKernelState -> skipped with warning
		const machineB1 = createTempDir("prime-b1-");
		const importedSkipped = await importSessionBundle({
			inputPath: bundlePath,
			agentDir: join(machineB1, "agent"),
			cwdOverride: machineB1,
		});
		expect(importedSkipped.restoredKernelState).toBe(false);
		expect(importedSkipped.warnings.some((w) => w.includes("Skipped Python kernel state"))).toBe(true);
		const artB1 = getSessionArtifactPath(join(machineB1, "agent", "sessions"), importedSkipped.sessionId);
		expect(existsSync(join(artB1, "kernel-state.dill"))).toBe(false);

		// Re-package bundle with a different sourcePlatform to test cross-platform warning
		const repackedDir = createTempDir("prime-cross-plat-");
		const extracted = await extractTarGzArchive(bundlePath, join(repackedDir, "raw"));
		const manifestPath = extracted.get("manifest.json")!.diskPath;
		const manifest = JSON.parse(readFileSync(manifestPath, "utf8")) as SessionBundleManifest;
		manifest.sourcePlatform = process.platform === "win32" ? "linux" : "win32";
		const crossPlatformBundle = join(repackedDir, `cross${SESSION_BUNDLE_EXTENSION}`);
		await createTarGzArchive(crossPlatformBundle, [
			{ archivePath: "manifest.json", content: Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`, "utf8") },
			...[...extracted.entries()]
				.filter(([p]) => p !== "manifest.json")
				.map(([archivePath, file]) => ({ archivePath, sourcePath: file.diskPath, size: file.size })),
		]);

		// Import WITH includeKernelState: true -> restored + cross-platform warning
		const machineB2 = createTempDir("prime-b2-");
		const importedRestored = await importSessionBundle({
			inputPath: crossPlatformBundle,
			agentDir: join(machineB2, "agent"),
			cwdOverride: machineB2,
			includeKernelState: true,
		});
		expect(importedRestored.restoredKernelState).toBe(true);
		expect(importedRestored.warnings.some((w) => w.includes(manifest.sourcePlatform))).toBe(true);
		const artB2 = getSessionArtifactPath(join(machineB2, "agent", "sessions"), importedRestored.sessionId);
		expect(readFileSync(join(artB2, "kernel-state.dill"))).toEqual(Buffer.from([0x80, 0x04, 0x95, 0x11, 0x22, 0x33]));
		expect(existsSync(join(artB2, "kernel-state.json"))).toBe(true);
	});

	it("rewrites missing originalCwd to fallback with warning and rejects nonexistent cwdOverride", async () => {
		const fixture = createRichFixtureMachineA();
		// Point root & child headers to a guaranteed-nonexistent cwd before exporting
		const missingCwd = join(createTempDir("prime-gone-"), "does-not-exist-anywhere");
		const rawRoot = readFileSync(fixture.rootFile, "utf8").replaceAll(
			JSON.stringify(fixture.projectCwd),
			JSON.stringify(missingCwd),
		);
		writeFileSync(fixture.rootFile, rawRoot, "utf8");

		const bundlePath = join(createTempDir("prime-cwd-bundle-"), `cwd${SESSION_BUNDLE_EXTENSION}`);
		await exportSessionBundle({ sessionPath: fixture.rootFile, outputPath: bundlePath });

		const machineB = createTempDir("prime-cwd-b-");
		const agentDirB = join(machineB, "agent");

		// Explicit nonexistent cwdOverride must fail cleanly
		await expect(
			importSessionBundle({
				inputPath: bundlePath,
				agentDir: agentDirB,
				cwdOverride: join(machineB, "no-such-dir"),
			}),
		).rejects.toThrow(/does not exist or is not a directory/i);

		// Omitted cwdOverride falls back to process.cwd() and persists rewritten cwd in root and children
		const imported = await importSessionBundle({
			inputPath: bundlePath,
			agentDir: agentDirB,
		});
		expect(imported.cwd).toBe(process.cwd());
		expect(imported.warnings.some((w) => w.includes("remapped session cwd"))).toBe(true);
		const info = await readSessionInfo(imported.sessionPath);
		expect(info?.cwd).toBe(process.cwd());
	});

	it("handles same-machine re-import with remap (disambiguating name) and preserve (refusing collision)", async () => {
		const fixture = createRichFixtureMachineA();
		const bundlePath = join(createTempDir("prime-idpol-"), `same${SESSION_BUNDLE_EXTENSION}`);
		await exportSessionBundle({ sessionPath: fixture.rootFile, outputPath: bundlePath });

		// 1. idPolicy: "preserve" onto same machine refuses collision cleanly without touching existing session
		await expect(
			importSessionBundle({
				inputPath: bundlePath,
				agentDir: fixture.agentDir,
				idPolicy: "preserve",
			}),
		).rejects.toThrow(/already exists/i);
		expect(existsSync(fixture.rootFile)).toBe(true);

		// 2. idPolicy: "remap" onto same machine creates fresh IDs and disambiguates name
		const firstReimport = await importSessionBundle({
			inputPath: bundlePath,
			agentDir: fixture.agentDir,
			idPolicy: "remap",
		});
		expect(firstReimport.sessionId).not.toBe(fixture.rootId);
		expect(firstReimport.sessionName).toBe("Cross-Machine Mission (imported)");
		const firstInfo = await readSessionInfo(firstReimport.sessionPath);
		expect(firstInfo?.name).toBe("Cross-Machine Mission (imported)");

		// Re-importing a second time yields "(imported 2)"
		const secondReimport = await importSessionBundle({
			inputPath: bundlePath,
			agentDir: fixture.agentDir,
			idPolicy: "remap",
		});
		expect(secondReimport.sessionName).toBe("Cross-Machine Mission (imported 2)");

		// 3. idPolicy: "preserve" onto a clean Machine B preserves exact root & child IDs
		const cleanB = createTempDir("prime-preserve-b-");
		const preserved = await importSessionBundle({
			inputPath: bundlePath,
			agentDir: join(cleanB, "agent"),
			cwdOverride: cleanB,
			idPolicy: "preserve",
		});
		expect(preserved.sessionId).toBe(fixture.rootId);
		const artB = getSessionArtifactPath(join(cleanB, "agent", "sessions"), fixture.rootId);
		expect(existsSync(join(artB, "sub-a", `${fixture.childAId}.jsonl`))).toBe(true);
	});

	it("supports includeSubagents: false and default outputPath generation", async () => {
		const fixture = createRichFixtureMachineA();
		const outDir = createTempDir("prime-nosub-");
		const noSubPath = join(outDir, `nosub${SESSION_BUNDLE_EXTENSION}`);

		const noSubResult = await exportSessionBundle({
			sessionPath: fixture.rootFile,
			outputPath: noSubPath,
			includeSubagents: false,
		});
		expect(noSubResult.subagentCount).toBe(0);
		const extracted = await extractTarGzArchive(noSubPath, join(outDir, "check"));
		expect([...extracted.keys()].some((k) => k.includes("sub-a"))).toBe(false);

		// Default outputPath generation in current working directory
		const prevCwd = process.cwd();
		process.chdir(outDir);
		try {
			const defaultResult = await exportSessionBundle({ sessionPath: fixture.rootFile });
			expect(dirname(defaultResult.outputPath)).toBe(resolve(outDir));
			expect(basename(defaultResult.outputPath)).toMatch(/^Cross-Machine-Mission-\d{8}-\d{6}\.prime-session$/);
			expect(existsSync(defaultResult.outputPath)).toBe(true);
		} finally {
			process.chdir(prevCwd);
		}
	});
});

describe("session-bundle: security & atomic rollback guarantees", () => {
	function assertNoStagingLeaked(agentDir: string): void {
		const tmpRoot = join(agentDir, "tmp");
		if (!existsSync(tmpRoot)) return;
		expect(readdirSync(tmpRoot)).toEqual([]);
	}

	it.each([
		["zip-slip traversal", "../evil.txt", "0"],
		["nested zip-slip traversal", "artifacts/../../evil.txt", "0"],
		["absolute path", "/etc/passwd", "0"],
		["Windows drive letter", "C:evil.txt", "0"],
		["backslash path", "artifacts\\evil.txt", "0"],
		["symlink entry", "artifacts/link", "2"],
		["hardlink entry", "artifacts/hardlink", "1"],
		["FIFO entry", "artifacts/pipe", "6"],
	])("rejects %s and cleans up staging dir", async (_label, name, typeflag) => {
		const dir = createTempDir("prime-sec-");
		const badArchive = join(dir, `bad${SESSION_BUNDLE_EXTENSION}`);
		const agentDir = join(dir, "agent");
		writeRawTarGz(badArchive, [
			makeRawUstarBlock({
				name,
				typeflag,
				size: 0,
				linkname: typeflag === "1" || typeflag === "2" ? "/etc/passwd" : undefined,
			}),
		]);

		await expect(importSessionBundle({ inputPath: badArchive, agentDir, cwdOverride: dir })).rejects.toThrow();
		assertNoStagingLeaked(agentDir);
	});

	it("rejects corrupted SHA-256 checksum, missing manifest, and unlisted smuggled files with staging cleanup", async () => {
		const fixture = createRichFixtureMachineA();
		const dir = createTempDir("prime-integrity-");
		const agentDir = join(dir, "agent");
		const goodBundle = join(dir, `good${SESSION_BUNDLE_EXTENSION}`);
		await exportSessionBundle({ sessionPath: fixture.rootFile, outputPath: goodBundle });

		// 1. Missing manifest.json
		const noManifest = join(dir, `nomanifest${SESSION_BUNDLE_EXTENSION}`);
		await createTarGzArchive(noManifest, [{ archivePath: "session.jsonl", content: Buffer.from("{}\n", "utf8") }]);
		await expect(importSessionBundle({ inputPath: noManifest, agentDir, cwdOverride: dir })).rejects.toThrow(
			/missing manifest\.json/i,
		);
		assertNoStagingLeaked(agentDir);

		// 2. Corrupted SHA-256 checksum
		const extracted = await extractTarGzArchive(goodBundle, join(dir, "raw1"));
		const manifest = JSON.parse(
			readFileSync(extracted.get("manifest.json")!.diskPath, "utf8"),
		) as SessionBundleManifest;
		manifest.files[0]!.sha256 = "0".repeat(64);
		const badSha = join(dir, `badsha${SESSION_BUNDLE_EXTENSION}`);
		await createTarGzArchive(badSha, [
			{ archivePath: "manifest.json", content: Buffer.from(JSON.stringify(manifest), "utf8") },
			...[...extracted.entries()]
				.filter(([p]) => p !== "manifest.json")
				.map(([archivePath, f]) => ({ archivePath, sourcePath: f.diskPath, size: f.size })),
		]);
		await expect(importSessionBundle({ inputPath: badSha, agentDir, cwdOverride: dir })).rejects.toThrow(
			/checksum mismatch/i,
		);
		assertNoStagingLeaked(agentDir);

		// 3. Unlisted smuggled file
		const goodManifestRaw = readFileSync(extracted.get("manifest.json")!.diskPath);
		const smuggled = join(dir, `smuggled${SESSION_BUNDLE_EXTENSION}`);
		await createTarGzArchive(smuggled, [
			{ archivePath: "manifest.json", content: goodManifestRaw },
			...[...extracted.entries()]
				.filter(([p]) => p !== "manifest.json")
				.map(([archivePath, f]) => ({ archivePath, sourcePath: f.diskPath, size: f.size })),
			{ archivePath: "artifacts/smuggled.sh", content: Buffer.from("echo pwned\n", "utf8") },
		]);
		await expect(importSessionBundle({ inputPath: smuggled, agentDir, cwdOverride: dir })).rejects.toThrow(
			/unlisted file/i,
		);
		assertNoStagingLeaked(agentDir);
	});

	it("rejects decompression bombs and entry/file size limit violations", async () => {
		const dir = createTempDir("prime-limits-");
		const outDir = join(dir, "out");

		// Pure streaming gzip decompression bomb (all-zero payload) aborts gunzip immediately
		const gzipBombPath = join(dir, `gzip-bomb${SESSION_BUNDLE_EXTENSION}`);
		writeFileSync(gzipBombPath, gzipSync(Buffer.alloc(256 * 1024, 0)));
		await expect(extractTarGzArchive(gzipBombPath, join(outDir, "t0"), { maxTotalBytes: 64 * 1024 })).rejects.toThrow(
			/maximum uncompressed size limit/i,
		);

		// Tar entry exceeding maxTotalBytes and maxFileBytes rejected cleanly
		const bombPath = join(dir, `bomb${SESSION_BUNDLE_EXTENSION}`);
		const payload = Buffer.alloc(128 * 1024, 0x41);
		await createTarGzArchive(bombPath, [{ archivePath: "big.bin", content: payload }]);

		await expect(extractTarGzArchive(bombPath, join(outDir, "t1"), { maxTotalBytes: 64 * 1024 })).rejects.toThrow(
			/maximum (total extracted|uncompressed) size limit/i,
		);

		await expect(extractTarGzArchive(bombPath, join(outDir, "t2"), { maxFileBytes: 64 * 1024 })).rejects.toThrow(
			/maximum single-file size limit/i,
		);

		const manyEntriesPath = join(dir, `many${SESSION_BUNDLE_EXTENSION}`);
		await createTarGzArchive(manyEntriesPath, [
			{ archivePath: "a.txt", content: Buffer.from("a") },
			{ archivePath: "b.txt", content: Buffer.from("b") },
			{ archivePath: "c.txt", content: Buffer.from("c") },
		]);
		await expect(extractTarGzArchive(manyEntriesPath, join(outDir, "t3"), { maxEntries: 2 })).rejects.toThrow(
			/maximum entry count limit/i,
		);
	});
});

describe("session-bundle: standalone raw .jsonl import and format detection", () => {
	it("detects bundle files by extension or gzip magic bytes and imports raw .jsonl gracefully", async () => {
		const dir = createTempDir("prime-raw-jsonl-");
		const agentDir = join(dir, "agent");
		const targetCwd = join(dir, "repo");
		mkdirSync(targetCwd, { recursive: true });

		const rawJsonlPath = join(dir, "standalone.jsonl");
		const origId = "0195b000-0000-7000-8000-000000000099";
		writeFileSync(
			rawJsonlPath,
			`${[
				JSON.stringify({
					type: "session",
					version: CURRENT_SESSION_VERSION,
					id: origId,
					timestamp: "2026-06-02T00:00:00.000Z",
					cwd: "/nonexistent/raw-source",
				}),
				JSON.stringify({
					type: "git_state",
					id: "g0",
					parentId: null,
					timestamp: "2026-06-02T00:00:01.000Z",
					git: { branch: "old" },
				}),
				JSON.stringify({
					type: "message",
					id: "u0",
					parentId: "g0",
					timestamp: "2026-06-02T00:00:02.000Z",
					message: { role: "user", content: "Hello standalone", timestamp: 1780358402000 },
				}),
				JSON.stringify({
					type: "session_info",
					id: "s0",
					parentId: "u0",
					timestamp: "2026-06-02T00:00:03.000Z",
					name: "Standalone Session",
				}),
			].join("\n")}\n`,
			"utf8",
		);

		expect(await isSessionBundleFile(rawJsonlPath)).toBe(false);
		expect(await isSessionBundleFile("foo.prime-session")).toBe(true);
		expect(await isSessionBundleFile("foo.tar.gz")).toBe(true);

		// Gzip file without bundle extension detected via magic bytes
		const magicNoExt = join(dir, "opaque-file");
		writeFileSync(magicNoExt, gzipSync(Buffer.from("hello")));
		expect(await isSessionBundleFile(magicNoExt)).toBe(true);

		const imported = await importSessionBundle({
			inputPath: rawJsonlPath,
			agentDir,
			cwdOverride: targetCwd,
		});
		expect(imported.sessionId).not.toBe(origId);
		expect(imported.cwd).toBe(resolve(targetCwd));
		expect(imported.sessionName).toBe("Standalone Session");
		expect(imported.subagentCount).toBe(0);

		const entries = parseSessionEntries(readFileSync(imported.sessionPath, "utf8"));
		expect(entries.some((e) => e.type === "git_state")).toBe(false);
		const u0 = entries.find((e) => e.type === "message" && e.id === "u0") as { parentId: string | null };
		expect(u0.parentId).toBeNull();
	});
});

describe("session-bundle: daemon protocol Rev 33 and DaemonMode wiring", () => {
	it("exposes Rev 33 session_bundle commands over DaemonMode", async () => {
		expect(DAEMON_SCHEMA_REVISION).toBe(33);
		expect(DAEMON_SCHEMA_ID).toBe("protocol-7-schema-33-4c9e7b2a1d6f");
		expect(DAEMON_DEFAULT_SERVER_CAPABILITIES).toContain("session_bundle");
		expect(DAEMON_COMMAND_COMPATIBILITY.export_session_bundle).toEqual({
			minProtocol: 7,
			minSchemaRevision: 33,
			capability: "session_bundle",
		});
		expect(DAEMON_COMMAND_COMPATIBILITY.import_session_bundle).toEqual({
			minProtocol: 7,
			minSchemaRevision: 33,
			capability: "session_bundle",
		});
		expect(DAEMON_COMMAND_PLANE.export_session_bundle).toBe("control");
		expect(DAEMON_COMMAND_PLANE.import_session_bundle).toBe("control");
		expect(isSessionPlaneDaemonCommand("export_session_bundle")).toBe(false);
		expect(isSessionPlaneDaemonCommand("import_session_bundle")).toBe(false);

		const fixture = createRichFixtureMachineA();
		const targetDir = createTempDir("prime-daemon-bundle-");
		const targetAgentDir = join(targetDir, "agent");
		const targetCwd = join(targetDir, "work");
		mkdirSync(targetAgentDir, { recursive: true });
		mkdirSync(targetCwd, { recursive: true });

		const socketPath =
			process.platform === "win32"
				? `\\\\.\\pipe\\prime-bundle-test-${randomUUID().slice(0, 12)}`
				: join(targetDir, "daemon.sock");
		const daemon = new AgentDaemon(socketPath, {
			defaultSessionConfig: {
				cwd: targetCwd,
				agentDir: targetAgentDir,
			},
		});
		await daemon.start();
		const client = new DaemonClient(socketPath);
		await client.connect();
		try {
			const hello = await client.waitForHello();
			expect(hello.schemaRevision).toBe(33);
			expect(hello.schemaId).toBe(DAEMON_SCHEMA_ID);
			expect(client.supportsServerCapability("session_bundle")).toBe(true);
			const bundleOut = join(targetDir, `daemon-out${SESSION_BUNDLE_EXTENSION}`);
			const exportResp = await client.request({
				type: "export_session_bundle",
				sessionPath: fixture.rootFile,
				outputPath: bundleOut,
			});
			expect(exportResp.success).toBe(true);
			if (exportResp.success) {
				const data = exportResp.data as { outputPath: string; subagentCount: number };
				expect(resolve(data.outputPath)).toBe(resolve(bundleOut));
				expect(data.subagentCount).toBe(2);
			}

			const importResp = await client.request({
				type: "import_session_bundle",
				inputPath: bundleOut,
				cwdOverride: targetCwd,
			});
			expect(importResp.success).toBe(true);
			if (importResp.success) {
				const data = importResp.data as { sessionId: string; sessionPath: string; subagentCount: number };
				expect(existsSync(data.sessionPath)).toBe(true);
				expect(data.subagentCount).toBe(2);

				// Verify list_saved_sessions immediately sees the imported root + subagents
				const listResp = await client.request({
					type: "list_saved_sessions",
					cwd: targetCwd,
					sessionDir: join(targetAgentDir, "sessions"),
					scope: "all",
				});
				expect(listResp.success).toBe(true);
				if (listResp.success) {
					const listed = (listResp.data as { sessions: Array<{ id: string; rlmDepth?: number }> }).sessions;
					expect(listed.some((s) => s.id === data.sessionId)).toBe(true);
					expect(listed.filter((s) => (s.rlmDepth ?? 0) > 0)).toHaveLength(2);
				}
			}
		} finally {
			client.close();
			const internals = daemon as unknown as {
				server?: { close: (cb: () => void) => void };
				cronScheduler?: { stop: () => void };
				summarizer?: { stop: () => void };
				signalCleanupHandlers?: Array<() => void>;
				cleanupSocketPath?: () => void;
			};
			internals.summarizer?.stop();
			for (const cleanup of internals.signalCleanupHandlers ?? []) cleanup();
			internals.cronScheduler?.stop();
			await new Promise<void>((resolveClose) => {
				if (!internals.server) resolveClose();
				else internals.server.close(() => resolveClose());
			});
			internals.cleanupSocketPath?.();
		}
	});
});

describe("session-bundle: CLI and TUI command parsing", () => {
	it("parses `prime-agent export` arguments accurately", () => {
		expect(parseExportCommandArgs(["abc123"])).toEqual({
			session: "abc123",
			outputPath: undefined,
			format: "bundle",
			includeKernelState: false,
			includeSubagents: true,
			json: false,
			sessionDir: undefined,
		});

		expect(
			parseExportCommandArgs([
				"abc123",
				"out.prime-session",
				"--format",
				"bundle",
				"--include-kernel",
				"--no-subagents",
				"--json",
			]),
		).toEqual({
			session: "abc123",
			outputPath: "out.prime-session",
			format: "bundle",
			includeKernelState: true,
			includeSubagents: false,
			json: true,
			sessionDir: undefined,
		});

		expect(parseExportCommandArgs(["s.jsonl", "--format=html"])).toMatchObject({
			session: "s.jsonl",
			format: "html",
		});
		expect(parseExportCommandArgs(["s.jsonl", "--format=jsonl"])).toMatchObject({
			session: "s.jsonl",
			format: "jsonl",
		});
		expect(() => parseExportCommandArgs([])).toThrow(/Usage:/);
		expect(() => parseExportCommandArgs(["s.jsonl", "--format", "zip"])).toThrow(/Invalid --format/);
		expect(() => parseExportCommandArgs(["s.jsonl", "--bogus"])).toThrow(/Unknown option for export/);
	});

	it("parses `prime-agent import` arguments accurately", () => {
		expect(parseImportCommandArgs(["backup.prime-session"])).toEqual({
			inputPath: "backup.prime-session",
			cwd: undefined,
			name: undefined,
			idPolicy: "remap",
			includeKernelState: false,
			open: false,
			json: false,
			sessionDir: undefined,
			daemonSocket: undefined,
			offline: false,
		});

		expect(
			parseImportCommandArgs([
				"backup.prime-session",
				"--cwd",
				"/repo",
				"--name",
				"Migrated Chat",
				"--id-policy=preserve",
				"--include-kernel",
				"--open",
				"--json",
			]),
		).toEqual({
			inputPath: "backup.prime-session",
			cwd: "/repo",
			name: "Migrated Chat",
			idPolicy: "preserve",
			includeKernelState: true,
			open: true,
			json: true,
			sessionDir: undefined,
			daemonSocket: undefined,
			offline: false,
		});

		expect(() => parseImportCommandArgs([])).toThrow(/Usage:/);
		expect(() => parseImportCommandArgs(["a.prime-session", "extra"])).toThrow(/Usage:/);
		expect(() => parseImportCommandArgs(["a.prime-session", "--id-policy", "invalid"])).toThrow(
			/Invalid --id-policy/,
		);
		expect(() => parseImportCommandArgs(["a.prime-session", "--unknown"])).toThrow(/Unknown option for import/);
	});

	it("parses TUI /export and /import slash command arguments", () => {
		expect(parseExportSlashCommandOptions("")).toEqual({
			outputPath: undefined,
			isBundle: false,
			includeKernelState: false,
			includeSubagents: true,
		});
		expect(parseExportSlashCommandOptions("--bundle --include-kernel --no-subagents")).toEqual({
			outputPath: undefined,
			isBundle: true,
			includeKernelState: true,
			includeSubagents: false,
		});
		expect(parseExportSlashCommandOptions('"my backup.prime-session" --include-kernel')).toEqual({
			outputPath: "my backup.prime-session",
			isBundle: true,
			includeKernelState: true,
			includeSubagents: true,
		});
		expect(parseExportSlashCommandOptions("session.tar.gz")).toMatchObject({
			outputPath: "session.tar.gz",
			isBundle: true,
		});
		expect(parseExportSlashCommandOptions("transcript.jsonl")).toMatchObject({
			outputPath: "transcript.jsonl",
			isBundle: false,
		});

		expect(
			parseImportSlashCommandOptions(
				'"/tmp/my session.prime-session" --cwd "/work/repo" --include-kernel --preserve-ids',
			),
		).toEqual({
			inputPath: "/tmp/my session.prime-session",
			cwdOverride: "/work/repo",
			includeKernelState: true,
			idPolicy: "preserve",
			hasBundleFlags: true,
		});
		expect(parseImportSlashCommandOptions("session.jsonl")).toEqual({
			inputPath: "session.jsonl",
			cwdOverride: undefined,
			includeKernelState: false,
			idPolicy: "remap",
			hasBundleFlags: false,
		});
	});

	it("executes CLI export and import commands end-to-end with --json", async () => {
		const fixture = createRichFixtureMachineA();
		const workDir = createTempDir("prime-cli-e2e-");
		const targetSessionsDir = join(workDir, "target", "sessions");
		const targetCwd = join(workDir, "repo");
		mkdirSync(targetCwd, { recursive: true });
		const outBundle = join(workDir, `cli${SESSION_BUNDLE_EXTENSION}`);

		const prevAgentDir = process.env[ENV_AGENT_DIR];
		process.env[ENV_AGENT_DIR] = join(workDir, "target");
		const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
		try {
			await runExportCommand(parseExportCommandArgs([fixture.rootFile, outBundle, "--format", "bundle", "--json"]));
			expect(existsSync(outBundle)).toBe(true);
			const exportJson = JSON.parse(String(logSpy.mock.calls.at(-1)?.[0] ?? "{}"));
			expect(exportJson.rootSessionId).toBe(fixture.rootId);

			const { result } = await runImportCommand(
				parseImportCommandArgs([
					outBundle,
					"--session-dir",
					targetSessionsDir,
					"--cwd",
					targetCwd,
					"--name",
					"CLI Imported",
					"--json",
				]),
			);
			expect(result.sessionName).toBe("CLI Imported");
			expect(result.cwd).toBe(resolve(targetCwd));
			expect(existsSync(result.sessionPath)).toBe(true);
		} finally {
			logSpy.mockRestore();
			if (prevAgentDir === undefined) delete process.env[ENV_AGENT_DIR];
			else process.env[ENV_AGENT_DIR] = prevAgentDir;
		}
	});
});
