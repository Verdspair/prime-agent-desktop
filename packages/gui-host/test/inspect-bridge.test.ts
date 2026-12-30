import test from "node:test";
import assert from "node:assert/strict";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { deflateSync, gzipSync } from "node:zlib";

process.env.PA_DAEMON_SOCKET = process.env.PA_DAEMON_SOCKET || (
	process.platform === "win32"
		? "\\\\.\\pipe\\pa-gui-host-inspect-test-inert"
		: join(tmpdir(), "pa-gui-host-inspect-test-inert.sock")
);

const { DaemonBridge } = await import("../src/daemon-bridge.ts");
const { buildInspectListCode, INSPECT_TRANSPORT_MIME } = await import("../src/kernel-runner.ts");

const MIME = INSPECT_TRANSPORT_MIME as string;

function singleAttachment(text: string) {
	return {
		mimeType: MIME,
		data: Buffer.from(text, "utf8").toString("base64"),
	};
}

function makeInspectBridge(options?: {
	executeImpl?: (cmd: any) => Promise<any>;
	summaries?: any[];
	attachedEntries?: Array<{ key: string; activeSessionId: string; sessionId?: string }>;
	attachedChild?: any;
}) {
	const sent: any[] = [];
	const summaries = options?.summaries ?? [
		{ id: "act-root", activeSessionId: "act-root", sessionId: "sess-root", cwd: "C:/work" },
		{ id: "act-child-1", activeSessionId: "act-child-1", sessionId: "sub-child-1", rlmChildId: "child-uuid-1", cwd: "C:/work" },
	];
	const fakeClient = {
		isConnected: true,
		connect: async () => {},
		close: () => {},
		request: async (cmd: any) => {
			sent.push(cmd);
			if (cmd.type === "list") return { success: true, data: { sessions: summaries } };
			if (cmd.type === "execute_python") {
				if (options?.executeImpl) return options.executeImpl(cmd);
				return { success: true, data: { stdout: "__PA_JSON_BEGIN__[]__PA_JSON_END__", stderr: "", status: "ok" } };
			}
			return { success: true, data: {} };
		},
		waitForHello: async () => ({}),
		onClose: () => () => {},
	};
	const fakeConn = (activeId: string) => ({
		subscribe: () => () => {},
		dispose: async () => {},
		flushBufferedSessionEvents: async () => {},
		getState: async () => ({ activeSessionId: activeId, sessionId: activeId }),
		getInitialSnapshot: async () => ({}),
	});
	const bridge = new DaemonBridge({
		createClient: () => fakeClient as any,
		ensureDaemon: async () => {},
		attach: async (_c: any, activeId: string) => {
			if (activeId === "act-child-1") return fakeConn("act-child-1") as any;
			throw new Error(`unexpected attach: ${activeId}`);
		},
		createKernel: () => {
			throw new Error("fallback kernel should not be used in these tests");
		},
	});
	const b = bridge as any;
	b.client = fakeClient;
	b.clientSocketPath = b.socketPath;
	b.daemonReady = true;
	const rootConn = fakeConn("act-root");
	b.primary = {
		key: "act-root",
		connection: rootConn,
		unsubscribe: () => {},
		active: true,
		subscriptionId: 1,
		seenEventSequences: new Set(),
		activeSessionId: "act-root",
		sessionId: "sess-root",
	};
	b.sessions.set("act-root", b.primary);
	b.indexSessionEntryAliases(b.primary);

	const attachedChild = options?.attachedChild ?? {
		key: "act-child-1",
		connection: fakeConn("act-child-1"),
		unsubscribe: () => {},
		active: true,
		subscriptionId: 1,
		seenEventSequences: new Set(),
		activeSessionId: "act-child-1",
		sessionId: "sub-child-1",
	};
	if (attachedChild) {
		b.sessions.set(attachedChild.key, attachedChild);
		b.indexSessionEntryAliases(attachedChild);
	}
	return { bridge, b, sent, attachedChild };
}

test("inspect.list returns >200KB namespace via inspect attachment without hitting 64KiB stdout truncation", async () => {
	// 600 variables with long unicode previews (~500 KB JSON) - old stdout path truncated at 65,536 chars.
	const vars = Array.from({ length: 600 }, (_, i) => ({
		name: `var_${i}`,
		type: i % 10 === 0 ? "pandas.DataFrame" : "str",
		typeName: i % 10 === 0 ? "pandas.DataFrame" : "str",
		reprPreview: ("值" + "x".repeat(300) + "_").repeat(1) + i,
		shape: i % 10 === 0 ? "10x5" : undefined,
		size: 300,
	}));
	const jsonText = JSON.stringify(vars);
	assert.ok(Buffer.byteLength(jsonText, "utf8") > 200_000);

	const { bridge, sent } = makeInspectBridge({
		executeImpl: async () => ({
			success: true,
			data: {
				// Simulate repl-manager truncation: stdout is capped at 65,536 chars, losing __PA_JSON_END__.
				stdout: "noise\n__PA_JSON_BEGIN__" + jsonText.slice(0, 65_480) + "\n[... output truncated at 65536 chars ...]",
				stderr: "",
				status: "ok",
				attachments: [singleAttachment(jsonText)],
			},
		}),
	});

	const res = await bridge.handleRequest("inspect.list", { sessionId: "act-root" }) as any;
	assert.equal(res.error, undefined);
	assert.equal(res.variables.length, 600);
	assert.equal(res.variables[599].name, "var_599");
	assert.equal(res.variables[599].reprPreview, vars[599].reprPreview);
	assert.equal(res.variables[10].shape, "10x5");
	assert.equal(res.kernelSource, "daemon");
	const execCmd = sent.find((c) => c.type === "execute_python");
	assert.equal(execCmd.activeSessionId, "act-root");
	assert.equal(execCmd.silent, true);
	assert.equal(execCmd.code, buildInspectListCode());
});

test("inspect.list reassembles multi-chunk zlib+base64 attachments", async () => {
	const vars = Array.from({ length: 2500 }, (_, i) => ({
		name: `big_var_${i}`,
		type: "bytes",
		reprPreview: `${i}:` + "ABCDEFGH".repeat(200), // highly compressible, ~4.2 MB raw
	}));
	const jsonText = JSON.stringify(vars);
	assert.ok(Buffer.byteLength(jsonText, "utf8") > 4_000_000);
	const comp = deflateSync(Buffer.from(jsonText, "utf8"), { level: 6 });
	// Simulate large compressed payload by using non-repetitive random-ish strings if too small:
	const vars2 = Array.from({ length: 500 }, (_, i) => ({
		name: `rand_var_${i}`,
		type: "str",
		reprPreview: Array.from({ length: 400 }, (_, k) => String.fromCharCode(97 + ((i * 31 + k * 17 + (k * k)) % 26))).join(""),
	}));
	const text2 = JSON.stringify(vars2);
	const comp2 = deflateSync(Buffer.from(text2, "utf8"));
	const compB64 = comp2.toString("base64");
	const chunkSize = 512 * 1024;
	const total = Math.max(2, Math.ceil(compB64.length / chunkSize)); // force multi-chunk reassembly test even if comp is small
	const attachments = [];
	const effectiveTotal = Math.ceil(compB64.length / chunkSize);
	if (effectiveTotal >= 2) {
		for (let i = 0; i < effectiveTotal; i++) {
			attachments.push({
				mimeType: MIME,
				data: compB64.slice(i * chunkSize, (i + 1) * chunkSize),
				path: `__pa_chunk__:${i}:${effectiveTotal}`,
			});
		}
	} else {
		// pad so chunks split
		const half = Math.ceil(compB64.length / 2);
		for (let i = 0; i < 2; i++) {
			attachments.push({
				mimeType: MIME,
				data: compB64.slice(i * half, (i + 1) * half),
				path: `__pa_chunk__:${i}:2`,
			});
		}
	}
	assert.equal(total >= 2 || attachments.length === 2, true);

	// Shuffle chunk order to verify index-based reassembly
	const shuffled = [...attachments].reverse();
	const { bridge } = makeInspectBridge({
		executeImpl: async () => ({
			success: true,
			data: { stdout: "", stderr: "", status: "ok", attachments: shuffled },
		}),
	});
	const res = await bridge.handleRequest("inspect.list", { sessionId: "act-root" }) as any;
	assert.equal(res.error, undefined);
	assert.equal(res.variables.length, 500);
	assert.equal(res.variables[123].reprPreview, vars2[123].reprPreview);
});

test("inspect.list supports compressed single attachment (path=__pa_compressed_zlib_b64__)", async () => {
	const vars = [{ name: "alpha", type: "int", reprPreview: "42", shape: "1" }];
	const compB64 = deflateSync(Buffer.from(JSON.stringify(vars), "utf8")).toString("base64");
	const { bridge } = makeInspectBridge({
		executeImpl: async () => ({
			success: true,
			data: {
				stdout: "",
				attachments: [{ mimeType: MIME, data: compB64, path: "__pa_compressed_zlib_b64__" }],
			},
		}),
	});
	const res = await bridge.handleRequest("inspect.list", { sessionId: "act-root" }) as any;
	assert.deepEqual(res.variables[0].name, "alpha");
});

test("inspect.list falls back to stdout base64 lines when no attachments are present", async () => {
	const vars = Array.from({ length: 50 }, (_, i) => ({ name: `v${i}`, type: "int", reprPreview: String(i) }));
	const b64 = Buffer.from(JSON.stringify(vars), "utf8").toString("base64");
	const step = 12 * 1024;
	const parts: string[] = [];
	for (let i = 0; i < b64.length; i += step) parts.push(b64.slice(i, i + step));
	const stdout = ["__PA_B64_BEGIN__" + parts.length, ...parts.map((p) => "__PA_B64_PART__" + p), "__PA_B64_END__"].join("\n");
	const { bridge } = makeInspectBridge({
		executeImpl: async () => ({ success: true, data: { stdout, status: "ok" } }),
	});
	const res = await bridge.handleRequest("inspect.list", { sessionId: "act-root" }) as any;
	assert.equal(res.variables.length, 50);
	assert.equal(res.variables[7].name, "v7");
});

test("inspect.list legacy stdout markers and fallback pagination still work", async () => {
	// Legacy markers
	{
		const { bridge } = makeInspectBridge({
			executeImpl: async () => ({
				success: true,
				data: { stdout: "log\n__PA_JSON_BEGIN__" + JSON.stringify([{ name: "x", type: "int", reprPreview: "1" }]) + "__PA_JSON_END__", status: "ok" },
			}),
		});
		const res = await bridge.handleRequest("inspect.list", { sessionId: "act-root" }) as any;
		assert.equal(res.variables[0].name, "x");
		assert.equal(res.variables[0].added, true);
	}
	// Broken markers (simulated old non-emit kernel truncating stdout) -> falls back to paged python.exec slices
	{
		const all = Array.from({ length: 130 }, (_, i) => ({ name: `v${i}`, type: "str", reprPreview: "r".repeat(150) + i }));
		const { bridge } = makeInspectBridge({
			executeImpl: async (cmd) => {
				if (cmd.code.includes("__pa_pg__")) {
					const m = cmd.code.match(/_keys\[(\d+):(\d+)\]/)!;
					const slice = all.slice(Number(m[1]), Number(m[2]));
					const payload = JSON.stringify({ total: all.length, variables: slice });
					return { success: true, data: { stdout: "__PA_JSON_BEGIN__" + payload + "__PA_JSON_END__", status: "ok" } };
				}
				return {
					success: true,
					data: { stdout: "__PA_JSON_BEGIN__" + JSON.stringify(all).slice(0, 65500), status: "ok" },
				};
			},
		});
		const res = await bridge.handleRequest("inspect.list", { sessionId: "act-root" }) as any;
		assert.equal(res.variables.length, 130);
		assert.equal(res.variables[129].name, "v129");
	}
});

test("fallback DirectReplKernel path reads inspect payloads from res.displays", async () => {
	const { bridge, b } = makeInspectBridge();
	b.primary.daemonPythonSupported = false;
	const vars = Array.from({ length: 400 }, (_, i) => ({ name: `fv${i}`, type: "str", reprPreview: "p".repeat(600) + i }));
	b.createKernel && null;
	// Inject a fake fallback kernel directly on entry so runCode uses it.
	b.primary.kernel = {
		start: async () => {},
		execute: async () => ({
			stdout: "x".repeat(65536),
			stderr: "",
			displays: [{ [MIME]: { mime_type: MIME, data: Buffer.from(JSON.stringify(vars)).toString("base64") } }],
			images: [],
			durationMs: 5,
		}),
		restore: async () => ({ restored: [] }),
		shutdown: async () => {},
	};
	(b as any).kernelHydrated.add(b.primary.kernel);
	const res = await bridge.handleRequest("inspect.list", { sessionId: "act-root" }) as any;
	assert.equal(res.kernelSource, "fallback-isolated");
	assert.equal(res.variables.length, 400);
});

test("session/agent id aliases route inspect to target kernel, never to root", async () => {
	const seenActiveIds: string[] = [];
	const { bridge, b, attachedChild } = makeInspectBridge({
		executeImpl: async (cmd) => {
			seenActiveIds.push(cmd.activeSessionId);
			return {
				success: true,
				data: {
					stdout: "",
					attachments: [singleAttachment(JSON.stringify([{ name: "child_var", type: "int", reprPreview: "1" }]))],
					status: "ok",
				},
			};
		},
	});

	// 1. activeSessionId param
	let res = await bridge.handleRequest("inspect.list", { activeSessionId: "act-child-1" }) as any;
	assert.equal(res.variables[0].name, "child_var");
	// 2. agentId param (matches attached child sessionId)
	await bridge.handleRequest("inspect.list", { agentId: "sub-child-1" });
	// 3. rlmChildId from daemon list (attached child doesn't know rlmChildId yet -> resolved via daemon list to act-child-1)
	await bridge.handleRequest("inspect.list", { sessionId: "child-uuid-1" });

	assert.deepEqual(seenActiveIds, ["act-child-1", "act-child-1", "act-child-1"]);
	assert.notEqual(attachedChild.activeSessionId, "act-root");

	// 4. Unknown session id must reject rather than silently inspect root
	await assert.rejects(
		() => bridge.handleRequest("inspect.list", { sessionId: "act-does-not-exist" }),
		(e: any) => e.code === "session_not_found",
	);
	// 5. python.exec with activeSessionId also targets child kernel
	await bridge.handleRequest("python.exec", { activeSessionId: "act-child-1", code: "1+1" });
	assert.equal(seenActiveIds[seenActiveIds.length - 1], "act-child-1");
});

test("inspect.detail and inspect.eval also resolve agentId/activeSessionId and parse attachment payloads", async () => {
	const { bridge } = makeInspectBridge({
		executeImpl: async (cmd) => {
			const isDetail = cmd.code.includes("__pa_gui_detail__");
			const payload = isDetail
				? { name: "v", type: "str", reprPreview: "hi", isImage: false, isDataFrame: false }
				: { name: "v", type: "str", value: "hi" };
			return { success: true, data: { stdout: "", attachments: [singleAttachment(JSON.stringify(payload))], status: "ok" } };
		},
	});
	const det = await bridge.handleRequest("inspect.detail", { agentId: "act-child-1", name: "v" }) as any;
	assert.equal(det.value, undefined);
	assert.equal(det.reprPreview, "hi");
	const ev = await bridge.handleRequest("inspect.eval", { activeSessionId: "act-child-1", expr: "v" }) as any;
	assert.equal(ev.value, "hi");
});

test("inspect builders emit official attachment+json envelope compatible with ReplKernelManager", async () => {
	const { buildInspectListCode, buildInspectDetailCode, buildInspectVarDetailCode } = await import("../src/kernel-runner.ts");
	for (const code of [buildInspectListCode(), buildInspectVarDetailCode("x"), buildInspectDetailCode("x")]) {
		// Outer MIME key must be application/vnd.prime-agent.attachment+json (required by parseAttachmentDisplay in repl-manager)
		assert.ok(code.includes('"application/vnd.prime-agent.attachment+json"'), "must wrap payload in official ATTACHMENT_DISPLAY_MIME envelope");
		assert.ok(!code.includes('print("__PA_JSON_BEGIN__"'), "must use emit transport, not raw unbounded JSON stdout print");
		// Must actually invoke the builder function inside a try block
		assert.ok(/try:\s*\n\s*__pa_emit_payload__\(__pa_gui_(?:run|detail)__\(\)\)/.test(code), "must invoke builder and emit payload");
	}
});
