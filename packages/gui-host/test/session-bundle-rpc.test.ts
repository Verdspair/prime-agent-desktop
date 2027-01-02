import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { exportSessionBundle, isSessionBundleFile } from "../../coding-agent/src/core/session-bundle.ts";
import { DaemonBridge } from "../src/daemon-bridge.ts";
import { resolveDesktopDaemonSocket } from "../src/desktop-paths.ts";

function withSavedEnv(keys: readonly string[], fn: () => Promise<void> | void): Promise<void> {
	const saved = new Map<string, string | undefined>();
	for (const k of keys) saved.set(k, process.env[k]);
	return Promise.resolve()
		.then(fn)
		.finally(() => {
			for (const [k, v] of saved.entries()) {
				if (v === undefined) delete process.env[k];
				else process.env[k] = v;
			}
		});
}

function createSampleSessionFile(sessionDir: string, id: string, cwd: string, name = "Demo Session"): string {
	mkdirSync(sessionDir, { recursive: true });
	const filePath = join(sessionDir, `${id}.jsonl`);
	const now = new Date().toISOString();
	const lines = [
		JSON.stringify({ type: "session", version: 3, id, timestamp: now, cwd }),
		JSON.stringify({ type: "session_info", id: "info-1", parentId: null, timestamp: now, name }),
		JSON.stringify({
			type: "message",
			id: "msg-1",
			parentId: "info-1",
			timestamp: now,
			message: { role: "user", content: [{ type: "text", text: "Hello across machines" }] },
		}),
		JSON.stringify({
			type: "message",
			id: "msg-2",
			parentId: "msg-1",
			timestamp: now,
			message: { role: "assistant", content: [{ type: "text", text: "Ready to continue!" }] },
		}),
	];
	writeFileSync(filePath, `${lines.join("\n")}\n`, "utf8");
	return filePath;
}

function makeFakeConnection(overrides: Record<string, unknown> = {}) {
	return {
		subscribe: () => () => {},
		getState: async () => ({
			activeSessionId: "act-1",
			sessionId: "sid-1",
			cwd: process.cwd(),
			sessionFile: undefined as string | undefined,
			model: { provider: "openai", id: "gpt-5" },
			thinkingLevel: "medium",
			isStreaming: false,
			isCompacting: false,
		}),
		getInitialSnapshot: async () => ({ messages: [] }),
		flushBufferedSessionEvents: async () => {},
		abort: async () => {},
		prompt: async () => {},
		newSession: async () => ({ cancelled: false }),
		switchSession: async () => ({ cancelled: false }),
		fork: async () => ({ cancelled: false }),
		compact: async () => ({}),
		setModel: async () => ({ provider: "openai", id: "gpt-5", name: "GPT-5" }),
		setThinkingLevel: async () => {},
		setSessionName: async () => {},
		renameSavedSession: async () => {},
		exportToHtml: async (out?: string) => out ?? "out.html",
		exportToJsonl: async (out?: string) => out ?? "out.jsonl",
		reload: async () => {},
		importFromJsonl: async () => ({ cancelled: false }),
		refine: async () => ({}),
		startSideQuestion: async () => {},
		respondToExtensionUiRequest: async () => {},
		setRlmMaxDepth: async () => ({}),
		watchSession: async () => undefined,
		dispose: async () => {},
		...overrides,
	};
}

test("session.export(format=bundle) forwards to Rev 33 daemon and surfaces full metadata", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-gui-bundle-export-rpc-"));
	try {
		const sessionPath = createSampleSessionFile(
			join(dir, "sessions"),
			"01a20000-0000-7000-8000-000000000001",
			dir,
			"Work",
		);
		const outPath = join(dir, "out", "work.prime-session");
		const requests: Array<Record<string, unknown>> = [];

		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			onClose: () => () => {},
			supportsServerCapability: (cap: string) => cap === "session_bundle",
			request: async (cmd: Record<string, unknown> & { type: string }) => {
				requests.push(cmd);
				if (cmd.type === "export_session_bundle") {
					const actual = await exportSessionBundle({
						sessionPath: String(cmd.sessionPath),
						outputPath: String(cmd.outputPath),
						includeKernelState: Boolean(cmd.includeKernelState),
						includeSubagents: cmd.includeSubagents !== false,
					});
					return { success: true, data: actual };
				}
				return { success: true, data: {} };
			},
		};

		const bridge = new DaemonBridge({
			createClient: () => fakeClient as never,
			ensureDaemon: async () => {},
			attach: async () => makeFakeConnection() as never,
		});

		const res = (await bridge.handleRequest("session.export", {
			sessionPath,
			format: "bundle",
			outputPath: outPath,
			includeKernelState: false,
		})) as Record<string, unknown>;

		assert.equal(res.ok, true);
		assert.equal(res.format, "bundle");
		assert.equal(res.outputPath, resolve(outPath));
		assert.equal(res.rootSessionId, "01a20000-0000-7000-8000-000000000001");
		assert.equal(res.sessionName, "Work");
		assert.equal(res.subagentCount, 0);
		assert.ok(Number(res.fileCount) >= 1);
		assert.ok(Number(res.size) > 0);
		assert.equal(existsSync(outPath), true);
		assert.equal(await isSessionBundleFile(outPath), true);
		assert.equal(
			requests.some((r) => r.type === "export_session_bundle"),
			true,
		);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("session.export(format=bundle) falls back locally when daemon lacks session_bundle capability", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-gui-bundle-export-fallback-"));
	try {
		const sessionPath = createSampleSessionFile(
			join(dir, "sessions"),
			"01a20000-0000-7000-8000-000000000002",
			dir,
			"Legacy",
		);
		const outPath = join(dir, "legacy.prime-session");

		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			onClose: () => () => {},
			supportsServerCapability: () => false,
			request: async () => {
				throw new Error("should not call daemon when capability is false");
			},
		};

		const bridge = new DaemonBridge({
			createClient: () => fakeClient as never,
			ensureDaemon: async () => {},
			attach: async () => makeFakeConnection() as never,
		});

		const res = (await bridge.handleRequest("session.export", {
			sessionPath,
			outputPath: outPath,
		})) as Record<string, unknown>;

		assert.equal(res.ok, true);
		assert.equal(res.format, "bundle");
		assert.equal(existsSync(outPath), true);
		assert.equal(await isSessionBundleFile(outPath), true);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("session.import isolates into desktop agentDir on fallback and emits sessions.changed + roster.update", async () => {
	const dir = realpathSync(mkdtempSync(join(tmpdir(), "pa-gui-bundle-import-iso-")));
	const desktopAgentDir = join(dir, "desktop-agent-home");
	const targetCwd = join(dir, "target-workspace");
	mkdirSync(targetCwd, { recursive: true });
	const desktopSocket = resolveDesktopDaemonSocket();

	await withSavedEnv(["PA_DESKTOP_AGENT_DIR", "PA_DESKTOP_SESSION_DIR", "PA_DAEMON_SOCKET"], async () => {
		process.env.PA_DESKTOP_AGENT_DIR = desktopAgentDir;
		delete process.env.PA_DESKTOP_SESSION_DIR;
		process.env.PA_DAEMON_SOCKET = desktopSocket;
		try {
			const srcSession = createSampleSessionFile(
				join(dir, "src-sessions"),
				"01a20000-0000-7000-8000-000000000003",
				join(dir, "nonexistent-origin-machine-cwd"),
				"Portable Session",
			);
			const bundlePath = join(dir, "portable.prime-session");
			await exportSessionBundle({ sessionPath: srcSession, outputPath: bundlePath });

			const pushed: Array<{ event: string; data: unknown }> = [];
			const bridge = new DaemonBridge({
				ensureDaemon: async () => {
					throw new Error("daemon offline");
				},
				createClient: () => {
					throw new Error("daemon offline");
				},
				attach: async () => makeFakeConnection() as never,
			});
			bridge.setEventSink((ev) => pushed.push(ev));

			const res = (await bridge.handleRequest("session.import", {
				inputPath: bundlePath,
				cwdOverride: targetCwd,
				nameOverride: "Imported Copy",
			})) as Record<string, unknown>;

			assert.equal(res.ok, true);
			assert.equal(res.sessionName, "Imported Copy");
			assert.equal(res.cwd, resolve(targetCwd));
			assert.equal(res.subagentCount, 0);
			assert.equal(res.restoredKernelState, false);
			const importedPath = String(res.sessionPath);
			assert.equal(existsSync(importedPath), true);
			assert.ok(
				resolve(importedPath).startsWith(resolve(join(desktopAgentDir, "sessions"))),
				`expected imported session under isolated desktop sessions dir, got ${importedPath}`,
			);
			assert.notEqual(res.sessionId, "01a20000-0000-7000-8000-000000000003");
			const header = JSON.parse(readFileSync(importedPath, "utf8").split("\n")[0]);
			assert.equal(header.cwd, resolve(targetCwd));
			assert.equal(
				pushed.some((e) => e.event === "sessions.changed"),
				true,
			);
			assert.equal(
				pushed.some((e) => e.event === "roster.update"),
				true,
			);

			// Also verify standalone raw .jsonl import works through session.import
			const rawRes = (await bridge.handleRequest("session.import", {
				inputPath: srcSession,
				cwdOverride: targetCwd,
			})) as Record<string, unknown>;
			assert.equal(rawRes.ok, true);
			assert.equal(existsSync(String(rawRes.sessionPath)), true);
			assert.ok(resolve(String(rawRes.sessionPath)).startsWith(resolve(join(desktopAgentDir, "sessions"))));
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});

test("session.import forwards import_session_bundle to Rev 33 daemon with isolated sessionDir", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-gui-bundle-import-rpc-"));
	const desktopAgentDir = join(dir, "desktop-agent-home");
	const desktopSocket = resolveDesktopDaemonSocket();

	await withSavedEnv(["PA_DESKTOP_AGENT_DIR", "PA_DESKTOP_SESSION_DIR", "PA_DAEMON_SOCKET"], async () => {
		process.env.PA_DESKTOP_AGENT_DIR = desktopAgentDir;
		delete process.env.PA_DESKTOP_SESSION_DIR;
		process.env.PA_DAEMON_SOCKET = desktopSocket;
		try {
			const inputPath = join(dir, "incoming.prime-session");
			writeFileSync(inputPath, "placeholder", "utf8");
			const daemonRequests: Array<Record<string, unknown>> = [];

			const fakeClient = {
				isConnected: true,
				connect: async () => {},
				close: () => {},
				waitForHello: async () => ({}),
				onClose: () => () => {},
				supportsServerCapability: (cap: string) => cap === "session_bundle",
				request: async (cmd: Record<string, unknown> & { type: string }) => {
					daemonRequests.push(cmd);
					if (cmd.type === "import_session_bundle") {
						return {
							success: true,
							data: {
								sessionId: "01a20000-0000-7000-8000-000000000099",
								sessionPath: join(desktopAgentDir, "sessions", "01a20000-0000-7000-8000-000000000099.jsonl"),
								cwd: dir,
								sessionName: "From Daemon",
								subagentCount: 2,
								restoredKernelState: false,
								warnings: ["cross-platform note"],
							},
						};
					}
					return { success: true, data: {} };
				},
			};

			const bridge = new DaemonBridge({
				createClient: () => fakeClient as never,
				ensureDaemon: async () => {},
				attach: async () => makeFakeConnection() as never,
			});

			const res = (await bridge.handleRequest("session.import", {
				inputPath,
				idPolicy: "preserve",
				includeKernelState: true,
			})) as Record<string, unknown>;

			assert.equal(res.ok, true);
			assert.equal(res.sessionName, "From Daemon");
			assert.equal(res.subagentCount, 2);
			assert.deepEqual(res.warnings, ["cross-platform note"]);
			const req = daemonRequests.find((r) => r.type === "import_session_bundle");
			assert.ok(req);
			assert.equal(req.sessionDir, join(desktopAgentDir, "sessions"));
			assert.equal(req.idPolicy, "preserve");
			assert.equal(req.includeKernelState, true);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});

test("slash.execute supports /export bundle flags and /import bundle + raw jsonl", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-gui-slash-bundle-"));
	try {
		const srcSession = createSampleSessionFile(
			join(dir, "sessions"),
			"01a20000-0000-7000-8000-000000000004",
			dir,
			"Slash",
		);
		const bundlePath = join(dir, "slash.prime-session");
		await exportSessionBundle({ sessionPath: srcSession, outputPath: bundlePath });

		const exportBundleCalls: unknown[] = [];
		const importBundleCalls: unknown[] = [];
		const switchCalls: unknown[] = [];
		const jsonlImportCalls: unknown[] = [];
		const pushed: Array<{ event: string; data: unknown }> = [];

		const conn = makeFakeConnection({
			getState: async () => ({
				activeSessionId: "act-slash",
				sessionId: "01a20000-0000-7000-8000-000000000004",
				cwd: dir,
				sessionFile: srcSession,
				model: { provider: "openai", id: "gpt-5" },
				thinkingLevel: "medium",
				isStreaming: false,
				isCompacting: false,
			}),
			exportSessionBundle: async (opts: Record<string, unknown>) => {
				exportBundleCalls.push(opts);
				return {
					outputPath: bundlePath,
					rootSessionId: "01a20000-0000-7000-8000-000000000004",
					fileCount: 3,
					totalBytes: 512,
					subagentCount: 1,
					includesKernelState: Boolean(opts.includeKernelState),
					warnings: [],
				};
			},
			importSessionBundle: async (opts: Record<string, unknown>) => {
				importBundleCalls.push(opts);
				return {
					sessionId: "01a20000-0000-7000-8000-000000000055",
					sessionPath: srcSession,
					cwd: dir,
					sessionName: "Slash Imported",
					subagentCount: 1,
					restoredKernelState: false,
					warnings: [],
				};
			},
			switchSession: async (sessionPath: string, opts?: Record<string, unknown>) => {
				switchCalls.push({ sessionPath, opts });
				return { cancelled: false };
			},
			importFromJsonl: async (inputPath: string, cwdOverride?: string) => {
				jsonlImportCalls.push({ inputPath, cwdOverride });
				return { cancelled: false };
			},
		});

		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			waitForHello: async () => ({}),
			onClose: () => () => {},
			request: async (cmd: { type: string }) => {
				if (cmd.type === "list") {
					return {
						success: true,
						data: {
							sessions: [
								{
									activeSessionId: "act-slash",
									sessionId: "01a20000-0000-7000-8000-000000000004",
									cwd: dir,
									sessionFile: srcSession,
								},
							],
						},
					};
				}
				return { success: true, data: {} };
			},
		};

		const bridge = new DaemonBridge({
			createClient: () => fakeClient as never,
			ensureDaemon: async () => {},
			attach: async () => conn as never,
		});
		bridge.setEventSink((ev) => pushed.push(ev));

		await bridge.handleRequest("session.open", { activeSessionId: "act-slash", setPrimary: true });

		const expRes = (await bridge.handleRequest("slash.execute", {
			sessionId: "act-slash",
			command: `/export "${bundlePath}" --include-kernel`,
		})) as { handled: string; command: string; result: Record<string, unknown> };
		assert.equal(expRes.handled, "rpc");
		assert.equal(expRes.command, "export");
		assert.equal(expRes.result.path, bundlePath);
		assert.equal(exportBundleCalls.length, 1);
		assert.equal((exportBundleCalls[0] as Record<string, unknown>).includeKernelState, true);

		const impRes = (await bridge.handleRequest("slash.execute", {
			sessionId: "act-slash",
			command: `/import "${bundlePath}" --cwd "${dir}" --preserve-ids`,
		})) as { handled: string; command: string; result: Record<string, unknown> };
		assert.equal(impRes.handled, "rpc");
		assert.equal(impRes.command, "import");
		assert.equal(impRes.result.sessionId, "01a20000-0000-7000-8000-000000000055");
		assert.equal(importBundleCalls.length, 1);
		assert.equal((importBundleCalls[0] as Record<string, unknown>).idPolicy, "preserve");
		assert.equal(switchCalls.length, 1);
		assert.equal(
			pushed.some((e) => e.event === "sessions.changed"),
			true,
		);

		// Legacy raw .jsonl without bundle flags still uses importFromJsonl
		await bridge.handleRequest("slash.execute", {
			sessionId: "act-slash",
			command: `/import "${srcSession}"`,
		});
		assert.equal(jsonlImportCalls.length, 1);
		assert.equal((jsonlImportCalls[0] as Record<string, unknown>).inputPath, srcSession);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});
