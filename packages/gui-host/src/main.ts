import { randomUUID } from "node:crypto";
import { createServer, type Server, type Socket } from "node:net";
import { existsSync, writeFileSync, unlinkSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { StringDecoder } from "node:string_decoder";
import { fileURLToPath, pathToFileURL } from "node:url";
import { DaemonBridge } from "./daemon-bridge.js";
import { GuiCommandRelay, GuiCommandRelayError } from "./gui-command-relay.js";
import {
	BridgeError,
	isRecord,
	toErrorBody,
	type RpcEvent,
	type RpcRequest,
	type RpcResponse,
} from "./protocol.js";

export interface GuiHostServerOptions {
	pipePath?: string;
	bridge?: DaemonBridge;
	defaultTimeoutMs?: number;
}

interface ClientConnection {
	id: string;
	socket: Socket;
	decoder: StringDecoder;
	buffer: string;
	discardingOversizedLine: boolean;
	writeChain: Promise<void>;
	closed: boolean;
	isDesktop: boolean;
	inFlightIds: Set<string>;
}

const MAX_NDJSON_LINE_CHARS = 256 * 1024 * 1024;

export function resolvePipePath(explicit?: string): string {
	const argIdx = process.argv.indexOf("--pipe");
	const argPipe = argIdx !== -1 ? process.argv[argIdx + 1] : undefined;
	const chosen = explicit || process.env.PA_GUI_PIPE || argPipe;
	if (chosen) {
		// Accept bare names (no path separators / pipe prefix) and turn them into full Windows pipe paths.
		if (process.platform === "win32" && !chosen.startsWith("\\\\.\\pipe\\") && !chosen.includes("/") && !chosen.includes("\\")) {
			return `\\\\.\\pipe\\${chosen}`;
		}
		return chosen;
	}
	if (process.platform === "win32") {
		return `\\\\.\\pipe\\prime-agent-gui-${process.pid}`;
	}
	return `/tmp/prime-agent-gui-${process.pid}.sock`;
}

export class GuiHostServer {
	readonly pipePath: string;
	readonly bridge: DaemonBridge;
	private readonly server: Server;
	private readonly clients = new Set<ClientConnection>();
	private readonly defaultTimeoutMs: number;
	readonly relay = new GuiCommandRelay();
	private listeningPromise: Promise<void> | undefined;
	private stopping = false;

	constructor(options: GuiHostServerOptions = {}) {
		this.pipePath = resolvePipePath(options.pipePath);
		this.bridge = options.bridge ?? new DaemonBridge();
		const rawTimeout = options.defaultTimeoutMs ?? Number(process.env.PA_GUI_REQUEST_TIMEOUT_MS || 60_000);
		this.defaultTimeoutMs = Number.isFinite(rawTimeout) && rawTimeout > 0 ? rawTimeout : 60_000;
		this.bridge.setEventSink((event) => this.broadcastEvent(event));
		this.server = createServer((socket) => this.acceptClient(socket));
		this.server.on("error", (error) => {
			process.stderr.write(`[gui-host] server error: ${error.message}\n`);
		});
	}

	start(): Promise<void> {
		if (this.listeningPromise) return this.listeningPromise;
		this.listeningPromise = new Promise<void>((resolveListen, rejectListen) => {
			const onError = (error: Error) => {
				this.listeningPromise = undefined;
				rejectListen(error);
			};
			this.server.once("error", onError);
			this.server.listen(this.pipePath, () => {
				this.server.off("error", onError);
				const pipeFile = process.env.PA_GUI_PIPE_FILE;
				if (pipeFile) {
					try { writeFileSync(pipeFile, this.pipePath, "utf8"); } catch { /* non-fatal */ }
				}
				// Machine-readable discovery line on stdout for the parent process.
				process.stdout.write(`${JSON.stringify({ event: "gui_host.listening", pipe: this.pipePath, pid: process.pid })}\n`);
				resolveListen();
			});
		});
		return this.listeningPromise;
	}

	private acceptClient(socket: Socket): void {
		socket.setNoDelay(true);
		const client: ClientConnection = {
			id: `conn-${randomUUID()}`,
			socket,
			decoder: new StringDecoder("utf8"),
			buffer: "",
			discardingOversizedLine: false,
			writeChain: Promise.resolve(),
			closed: false,
			isDesktop: false,
			inFlightIds: new Set<string>(),
		};
		this.clients.add(client);
		this.relay.registerConnection(client);
		socket.on("data", (chunk: Buffer) => {
			if (client.closed) return;
			client.buffer += client.decoder.write(chunk);
			this.drainLines(client);
		});
		const cleanup = () => {
			if (client.closed) return;
			client.closed = true;
			this.relay.unregisterConnection(client.id);
			const trailing = client.decoder.end();
			if (trailing) client.buffer += trailing;
			if (client.buffer.includes("\n")) this.drainLines(client);
			client.buffer = "";
			client.discardingOversizedLine = false;
			this.clients.delete(client);
		};
		socket.on("end", cleanup);
		socket.on("close", cleanup);
		socket.on("error", (error) => {
			process.stderr.write(`[gui-host] client socket error: ${error.message}\n`);
			cleanup();
		});
	}

	private drainLines(client: ClientConnection): void {
		let idx = client.buffer.indexOf("\n");
		while (idx !== -1) {
			const rawLine = client.buffer.slice(0, idx).replace(/\r$/, "");
			client.buffer = client.buffer.slice(idx + 1);
			if (client.discardingOversizedLine) {
				client.discardingOversizedLine = false;
			} else if (rawLine.trim().length > 0) {
				void this.handleLine(client, rawLine);
			}
			idx = client.buffer.indexOf("\n");
		}
		// Guard against a single unbounded line without newline (keep generous 256 MiB cap).
		if (client.buffer.length > MAX_NDJSON_LINE_CHARS) {
			if (!client.discardingOversizedLine) {
				client.discardingOversizedLine = true;
				this.sendResponse(client, {
					id: "",
					ok: false,
					error: { code: "frame_too_large", message: "Line exceeded 256 MiB without newline" },
				});
			}
			client.buffer = "";
		}
	}

	private async handleLine(client: ClientConnection, line: string): Promise<void> {
		let parsed: unknown;
		try {
			parsed = JSON.parse(line);
		} catch (error) {
			this.sendResponse(client, {
				id: "",
				ok: false,
				error: { code: "parse_error", message: `Invalid JSON line: ${error instanceof Error ? error.message : String(error)}` },
			});
			return;
		}
		if (!isRecord(parsed) || typeof parsed.id !== "string" || typeof parsed.method !== "string") {
			this.sendResponse(client, {
				id: isRecord(parsed) && typeof parsed.id === "string" ? parsed.id : "",
				ok: false,
				error: { code: "invalid_request", message: "Request must be an object with string id and method" },
			});
			return;
		}
		const req = parsed as unknown as RpcRequest;
		// Per-client in-flight tracking prevents collisions between Python and Rust req-N ids.
		if (client.inFlightIds.has(req.id)) {
			this.sendResponse(client, {
				id: req.id,
				ok: false,
				error: { code: "duplicate_id", message: `Request id "${req.id}" is already in flight` },
			});
			return;
		}
		client.inFlightIds.add(req.id);
		const params = isRecord(req.params) ? req.params : {};
		const timeoutMs = this.defaultTimeoutMs > 0 ? this.defaultTimeoutMs : 60_000;
		let timer: NodeJS.Timeout | undefined;
		const timeoutPromise = new Promise<never>((_, reject) => {
			timer = setTimeout(() => {
				reject(new BridgeError("timeout", `Method "${req.method}" timed out after ${timeoutMs} ms`));
			}, timeoutMs);
			if (typeof timer.unref === "function") timer.unref();
		});

		try {
			// 1. Check the agent <-> desktop GUI command relay first.
			// Relay errors are converted to JSON-RPC error responses directly so their
			// specific codes (unknown_command, desktop_not_connected, permission_denied) survive.
			let relayResult: { handled: boolean; result?: unknown };
			try {
				const relayWork = this.relay.handleMethod(req.method, params, client);
				// Prevent late rejections after timeout from becoming unhandled rejections.
				relayWork.catch(() => undefined);
				relayResult = await Promise.race([relayWork, timeoutPromise]);
			} catch (relayErr) {
				const re = relayErr as { code?: string; message?: string };
				this.sendResponse(client, {
					id: req.id,
					ok: false,
					error: {
						code: re?.code || "gui_relay_error",
						message: re?.message || String(relayErr),
					},
				});
				return;
			}
			if (relayResult.handled) {
				this.sendResponse(client, { id: req.id, ok: true, result: relayResult.result ?? null });
				return;
			}
			// 2. Fall back to the daemon bridge.
			const work = this.bridge.handleRequest(req.method, params);
			// Prevent late rejections after timeout from becoming unhandled rejections.
			work.catch(() => undefined);
			const result = await Promise.race([work, timeoutPromise]);
			this.sendResponse(client, { id: req.id, ok: true, result: result ?? null });
		} catch (error) {
			// Preserve GuiCommandRelayError codes (e.g. desktop_not_connected, permission_denied).
			if (error instanceof GuiCommandRelayError || (error instanceof Error && error.name === "GuiCommandRelayError")) {
				const e = error as { code?: string; message?: string };
				this.sendResponse(client, { id: req.id, ok: false, error: { code: e.code || "gui_relay_error", message: e.message || String(error) } });
			} else {
				this.sendResponse(client, { id: req.id, ok: false, error: toErrorBody(error) });
			}
		} finally {
			if (timer) clearTimeout(timer);
			client.inFlightIds.delete(req.id);
		}
	}

	private sendResponse(client: ClientConnection, response: RpcResponse): void {
		this.enqueueWrite(client, `${JSON.stringify(response)}\n`);
	}

	private broadcastEvent(event: RpcEvent): void {
		let line: string;
		try {
			line = `${JSON.stringify(event)}\n`;
		} catch (error) {
			process.stderr.write(`[gui-host] failed to serialize event "${event.event}": ${error instanceof Error ? error.message : String(error)}\n`);
			return;
		}
		for (const client of this.clients) {
			this.enqueueWrite(client, line);
		}
	}

	private enqueueWrite(client: ClientConnection, text: string): void {
		if (client.closed || client.socket.destroyed) return;
		client.writeChain = client.writeChain
			.then(() => {
				if (client.closed || client.socket.destroyed) return;
				return new Promise<void>((res) => {
					let settled = false;
					const done = () => {
						if (settled) return;
						settled = true;
						client.socket.off("close", done);
						client.socket.off("error", done);
						res();
					};
					client.socket.once("close", done);
					client.socket.once("error", done);
					try {
						client.socket.write(text, "utf8", done);
					} catch {
						done();
					}
				});
			})
			.catch(() => undefined);
	}

	async stop(): Promise<void> {
		if (this.stopping) return;
		this.stopping = true;
		for (const client of this.clients) {
			this.relay.unregisterConnection(client.id);
			client.closed = true;
			client.socket.destroy();
		}
		this.clients.clear();
		this.relay.dispose();
		if (this.server.listening) {
			await new Promise<void>((res) => {
				this.server.close(() => res());
			});
		}
		await this.bridge.dispose();
		if (process.platform !== "win32" && this.pipePath.startsWith("/")) {
			try { unlinkSync(this.pipePath); } catch { /* ignore */ }
		}
		const pipeFile = process.env.PA_GUI_PIPE_FILE;
		if (pipeFile) {
			try { unlinkSync(pipeFile); } catch { /* ignore */ }
		}
	}
}

export function configureDaemonLaunchArgv(): void {
	if (process.env.PA_DAEMON_USE_CURRENT_ENTRY === "1") return;
	const here = dirname(fileURLToPath(import.meta.url));
	const candidates = [
		process.env.PA_CLI_ENTRY,
		process.env.PA_DAEMON_CLI_ENTRY,
		resolve(here, "runtime/dist/bundle/cli.js"),
		resolve(here, "runtime/dist/cli.js"),
		resolve(here, "../../coding-agent/dist/cli.js"),
		resolve(here, "../../coding-agent/dist/bundle/cli.js"),
		resolve(here, "../node_modules/@earendil-works/pi-coding-agent/dist/cli.js"),
	].filter((c): c is string => Boolean(c));
	const cliEntry = candidates.find((c) => existsSync(c));
	if (cliEntry) {
		// ensureInteractiveDaemonRunning() spawns process.execPath [...execArgv, process.argv[1], "--mode", "daemon", ...].
		// Point argv[1] at the official CLI and clear node/tsx execArgv flags that only apply to TS sources.
		process.argv[1] = cliEntry;
		process.execArgv = [];
	}
}

export async function main(): Promise<void> {
	configureDaemonLaunchArgv();
	const host = new GuiHostServer();
	await host.start();
	let shuttingDown = false;
	const shutdown = () => {
		if (shuttingDown) return;
		shuttingDown = true;
		const forceTimer = setTimeout(() => process.exit(0), 3_000);
		if (typeof forceTimer.unref === "function") forceTimer.unref();
		void host.stop().finally(() => {
			clearTimeout(forceTimer);
			process.exit(0);
		});
	};
	process.on("SIGINT", shutdown);
	process.on("SIGTERM", shutdown);
	process.on("unhandledRejection", (reason) => {
		process.stderr.write(`[gui-host] unhandled rejection: ${reason instanceof Error ? reason.stack ?? reason.message : String(reason)}\n`);
	});
}

const entryPath = process.argv[1] ? resolve(process.argv[1]) : undefined;
if (entryPath && import.meta.url === pathToFileURL(entryPath).href) {
	void main().catch((error) => {
		process.stderr.write(`[gui-host] fatal: ${error instanceof Error ? error.stack ?? error.message : String(error)}\n`);
		process.exit(1);
	});
}
