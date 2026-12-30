import { mkdtempSync, rmSync } from "node:fs";
import { createServer, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { DaemonAgentConnection } from "../src/modes/agent-connection/daemon-agent-connection.js";
import type { AgentConnectionEvent } from "../src/modes/agent-connection/types.js";
import {
	createDaemonEventMeta,
	DAEMON_PROTOCOL_INFO,
	DAEMON_SCHEMA_REVISION,
	type DaemonOutbound,
	type DaemonPeerTransportTicket,
	type DaemonResponse,
} from "../src/modes/daemon/daemon-protocol.js";
import { createDaemonSessionTransport, DaemonRoutedClient } from "../src/modes/daemon/daemon-routed-client.js";
import { getDaemonSocketIdentity } from "../src/modes/daemon/daemon-socket.js";
import { DaemonWorkerClient } from "../src/modes/daemon/daemon-worker-client.js";

const HELLO = {
	type: "daemon_hello",
	socketPath: "/tmp/fake.sock",
	protocol: DAEMON_PROTOCOL_INFO,
	schemaRevision: DAEMON_SCHEMA_REVISION,
	clientId: "client-1",
	serverCapabilities: ["session_input_admission", "direct_peer_transport"],
} as const;

function makeFakeEndpoint(hello: unknown = HELLO) {
	const requests: { type: string }[] = [];
	const messageListeners = new Set<(message: DaemonOutbound) => void>();
	const closeListeners = new Set<(error: Error) => void>();
	let closeCount = 0;
	const client = {
		hello,
		isConnected: true,
		supportsServerCapability: (capability: string) =>
			Array.isArray((hello as { serverCapabilities?: string[] })?.serverCapabilities) &&
			(hello as { serverCapabilities: string[] }).serverCapabilities.includes(capability),
		onMessage: (listener: (message: DaemonOutbound) => void) => {
			messageListeners.add(listener);
			return () => {
				messageListeners.delete(listener);
			};
		},
		onClose: (listener: (error: Error) => void) => {
			closeListeners.add(listener);
			return () => {
				closeListeners.delete(listener);
			};
		},
		request: async (command: { type: string }): Promise<DaemonResponse> => {
			requests.push(command);
			return { type: "response", command: command.type, success: true };
		},
		close: () => {
			closeCount++;
			client.isConnected = false;
		},
	};
	return {
		requests,
		messageListeners,
		closeListeners,
		get closeCount() {
			return closeCount;
		},
		emitMessage: (message: DaemonOutbound) => {
			for (const listener of [...messageListeners]) listener(message);
		},
		emitClose: (error: Error) => {
			for (const listener of [...closeListeners]) listener(error);
		},
		client,
	};
}

describe("DaemonRoutedClient routing", () => {
	it("routes only session-plane commands the worker's own hello serves to the direct socket", async () => {
		const supervisor = makeFakeEndpoint();
		const direct = makeFakeEndpoint({ ...HELLO, serverCapabilities: [] });
		const routed = new DaemonRoutedClient(supervisor.client as never, direct.client as unknown as DaemonWorkerClient);

		await routed.request({ type: "abort", activeSessionId: "active-1" });
		expect(direct.requests.map((request) => request.type)).toEqual(["abort"]);

		// A worker "list" would mean something different; control-plane commands never go direct.
		await routed.request({ type: "list" });
		// The worker hello lacks session_input_admission, so prompt falls back to the supervisor.
		await routed.request({ type: "prompt", activeSessionId: "active-1", message: "hi" });
		expect(direct.requests.map((request) => request.type)).toEqual(["abort"]);
		expect(supervisor.requests.map((request) => request.type)).toEqual(["list", "prompt"]);
		routed.close();
	});

	it("disposeRouting closes the direct socket and unsubscribes supervisor listeners without closing the shared supervisor", async () => {
		const supervisor = makeFakeEndpoint();
		const direct = makeFakeEndpoint();
		const routed = new DaemonRoutedClient(supervisor.client as never, direct.client as unknown as DaemonWorkerClient);

		const routedMessages: DaemonOutbound[] = [];
		const routedCloses: Error[] = [];
		routed.onMessage((message) => routedMessages.push(message));
		routed.onClose((error) => routedCloses.push(error));

		expect(supervisor.messageListeners.size).toBe(1);
		expect(supervisor.closeListeners.size).toBe(1);
		expect(direct.messageListeners.size).toBe(1);
		expect(direct.closeListeners.size).toBe(1);

		routed.disposeRouting();
		// Idempotent second call
		routed.disposeRouting();

		expect(direct.closeCount).toBe(1);
		expect(routed.hasDirectTransport).toBe(false);
		expect(direct.messageListeners.size).toBe(0);
		expect(direct.closeListeners.size).toBe(0);
		expect(supervisor.messageListeners.size).toBe(0);
		expect(supervisor.closeListeners.size).toBe(0);
		expect(supervisor.closeCount).toBe(0);
		expect(supervisor.client.isConnected).toBe(true);

		// Supervisor remains fully usable and no leaked listeners receive further frames.
		supervisor.emitMessage({ type: "session_detached", activeSessionId: "active-1" });
		supervisor.emitClose(new Error("later close"));
		expect(routedMessages).toEqual([]);
		expect(routedCloses).toEqual([]);
		const res = await supervisor.client.request({ type: "list" });
		expect(res.success).toBe(true);
	});

	it("DaemonAgentConnection.dispose with closeClientOnDispose: false disposes routing after detach without closing supervisor", async () => {
		const supervisor = makeFakeEndpoint();
		const direct = makeFakeEndpoint();
		const callOrder: string[] = [];
		const origDirectRequest = direct.client.request;
		direct.client.request = async (command: { type: string }) => {
			callOrder.push(`direct:${command.type}`);
			return origDirectRequest(command);
		};
		const origDirectClose = direct.client.close;
		direct.client.close = () => {
			callOrder.push("direct:close");
			origDirectClose();
		};

		const routed = new DaemonRoutedClient(supervisor.client as never, direct.client as unknown as DaemonWorkerClient);
		const connection = new DaemonAgentConnection(routed, "active-1", { closeClientOnDispose: false });

		await connection.dispose();

		expect(callOrder).toEqual(["direct:detach", "direct:close"]);
		expect(direct.closeCount).toBe(1);
		expect(supervisor.closeCount).toBe(0);
		expect(supervisor.client.isConnected).toBe(true);
		expect(supervisor.messageListeners.size).toBe(0);
		expect(supervisor.closeListeners.size).toBe(0);
	});
});

describe("DaemonAgentConnection session_event metadata forwarding", () => {
	it("preserves sequence and cursor on both live and deferred-flush session_event emissions", async () => {
		const liveEndpoint = makeFakeEndpoint();
		const liveConn = new DaemonAgentConnection(liveEndpoint.client as never, "active-live", {
			closeClientOnDispose: false,
		});
		const liveEvents: AgentConnectionEvent[] = [];
		liveConn.subscribe((ev) => {
			liveEvents.push(ev);
		});

		liveEndpoint.emitMessage({
			type: "session_event",
			activeSessionId: "active-live",
			event: { type: "agent_start" },
			meta: createDaemonEventMeta("active-live", 11, "2026-12-30T00:00:00.000Z", "gen-live-1"),
		});
		await Promise.resolve();
		await Promise.resolve();

		expect(liveEvents).toEqual([
			{
				type: "session_event",
				event: { type: "agent_start" },
				sequence: 11,
				cursor: { generation: "gen-live-1", sequence: 11 },
			},
		]);
		await liveConn.dispose();

		const deferredEndpoint = makeFakeEndpoint();
		const deferredConn = new DaemonAgentConnection(deferredEndpoint.client as never, "active-deferred", {
			closeClientOnDispose: false,
			deferSessionEvents: true,
		});
		const deferredEvents: AgentConnectionEvent[] = [];
		deferredConn.subscribe((ev) => {
			deferredEvents.push(ev);
		});

		deferredEndpoint.emitMessage({
			type: "session_event",
			activeSessionId: "active-deferred",
			event: { type: "agent_start" },
			meta: createDaemonEventMeta("active-deferred", 21, "2026-12-30T00:00:00.000Z", "gen-def-1"),
		});
		deferredEndpoint.emitMessage({
			type: "session_event",
			activeSessionId: "active-deferred",
			event: { type: "turn_start" },
			meta: createDaemonEventMeta("active-deferred", 22, "2026-12-30T00:00:01.000Z", "gen-def-1"),
		});
		expect(deferredEvents).toEqual([]);

		await deferredConn.flushBufferedSessionEvents();
		expect(deferredEvents).toEqual([
			{
				type: "session_event",
				event: { type: "agent_start" },
				sequence: 21,
				cursor: { generation: "gen-def-1", sequence: 21 },
			},
			{
				type: "session_event",
				event: { type: "turn_start" },
				sequence: 22,
				cursor: { generation: "gen-def-1", sequence: 22 },
			},
		]);
		await deferredConn.dispose();
	});
});

describe("createDaemonSessionTransport", () => {
	it("never asks an old supervisor for a ticket", async () => {
		const supervisor = makeFakeEndpoint({ ...HELLO, serverCapabilities: [] });

		const transport = await createDaemonSessionTransport(supervisor.client as never, "active-1", false);

		expect(transport).toBe(supervisor.client);
		expect(supervisor.requests).toEqual([]);
	});

	it("falls back to the supervisor when the worker socket identity does not match the ticket", async () => {
		// test-policy: allow environment-gated-path -- POSIX Unix socket dev/ino identity does not exist on Windows named pipes
		if (process.platform === "win32") return;
		const directory = mkdtempSync(join(tmpdir(), "prime-agent-routed-ticket-"));
		const socketPath = join(directory, "worker.sock");
		const server = createServer();
		await new Promise<void>((resolveListen) => server.listen(socketPath, resolveListen));
		try {
			const identity = getDaemonSocketIdentity(socketPath)!;
			const ticket: DaemonPeerTransportTicket = {
				purpose: "session_client",
				socketPath,
				socketIdentity: { dev: identity.dev, ino: identity.ino + 1 },
				workerInstanceId: "instance-1",
				activeSessionId: "active-1",
				grantId: "grant-1",
				token: "token-1",
				expiresAt: new Date(Date.now() + 10_000).toISOString(),
			};
			const supervisor = makeFakeEndpoint();
			supervisor.client.request = async (command: { type: string }): Promise<DaemonResponse> => ({
				type: "response",
				command: command.type,
				success: true,
				data: ticket,
			});

			const transport = await createDaemonSessionTransport(supervisor.client as never, "active-1", false);

			expect(transport).toBe(supervisor.client);
		} finally {
			await new Promise<void>((resolveClose) => server.close(() => resolveClose()));
			rmSync(directory, { recursive: true, force: true });
		}
	});
});

describe("DaemonWorkerClient direct decoding", () => {
	function makeDirectClient() {
		const destroyed = vi.fn();
		const client = new DaemonWorkerClient("/tmp/prime-agent-direct.sock");
		const internals = client as unknown as {
			socket: Socket;
			channel: { send: ReturnType<typeof vi.fn>; close: ReturnType<typeof vi.fn> };
			directPeer: boolean;
			handleFrame(frame: { header: Record<string, unknown>; payload: Buffer }): void;
		};
		internals.socket = { destroyed: false, destroy: destroyed } as unknown as Socket;
		internals.channel = { send: vi.fn().mockResolvedValue(undefined), close: vi.fn() };
		internals.directPeer = true;
		return { client, internals, destroyed };
	}

	it.each([false, true])("handles the response before following frames (callback throws=%s)", async (throws) => {
		const { client, internals } = makeDirectClient();
		const order: string[] = [];
		client.onMessage((message) => order.push(message.type));
		const request = client.request({ type: "attach", activeSessionId: "active-1" }, 30000, {
			onResponse: () => {
				order.push("response");
				if (throws) throw new Error("response callback failed");
			},
		});
		internals.handleFrame({
			header: { kind: "outbound", outboundType: "response", requestId: "worker_1" },
			payload: Buffer.from(JSON.stringify({ type: "response", command: "attach", success: true })),
		});
		internals.handleFrame({
			header: { kind: "outbound", outboundType: "session_detached", payloadEncoding: "jsonl" },
			payload: Buffer.from(JSON.stringify({ type: "session_detached", activeSessionId: "active-1" })),
		});
		expect(order).toEqual(["response", "session_detached"]);
		if (throws) await expect(request).rejects.toThrow("response callback failed");
		else await expect(request).resolves.toMatchObject({ success: true });
		client.close();
	});

	it("emits decoded outbound frames to message listeners", () => {
		const { client, internals } = makeDirectClient();
		const messages: DaemonOutbound[] = [];
		client.onMessage((message) => messages.push(message));

		internals.handleFrame({
			header: { kind: "outbound", outboundType: "session_detached", payloadEncoding: "jsonl" },
			payload: Buffer.from(JSON.stringify({ type: "session_detached", activeSessionId: "active-1" })),
		});

		expect(messages).toEqual([{ type: "session_detached", activeSessionId: "active-1" }]);
	});

	it("closes the direct link on a malformed frame instead of throwing into consumers", () => {
		const { client, internals, destroyed } = makeDirectClient();
		const messages: DaemonOutbound[] = [];
		const closes: Error[] = [];
		client.onMessage((message) => messages.push(message));
		client.onClose((error) => closes.push(error));

		internals.handleFrame({
			header: { kind: "outbound", outboundType: "session_event", payloadEncoding: "jsonl" },
			payload: Buffer.from("{not json"),
		});

		expect(messages).toEqual([]);
		expect(destroyed).toHaveBeenCalledOnce();
		expect(closes).toHaveLength(1);
		expect(closes[0]?.name).toBe("DaemonSocketClosedError");
	});
});
