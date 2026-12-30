import { randomUUID } from "node:crypto";
import { createConnection, createServer, type Server, type Socket } from "node:net";
import { chmodSync, lstatSync, mkdirSync, readFileSync, realpathSync, renameSync, statSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { StringDecoder } from "node:string_decoder";
import { fileURLToPath, pathToFileURL } from "node:url";
import { DaemonBridge } from "./daemon-bridge.js";
import {
	ensurePrivateSocketDir,
	getCurrentUid,
	normalizeEndpointName,
	resolveBundledCliEntry,
	resolveDesktopBridgeEndpoint,
	validateUnixSocketPathLength,
} from "./desktop-paths.js";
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
	writeLine: (text: string) => void;
}

const MAX_NDJSON_LINE_CHARS = 256 * 1024 * 1024;
const SOCKET_PROBE_TIMEOUT_MS = 500;

export interface ResolvePipePathOptions {
	argv?: readonly string[];
	env?: NodeJS.ProcessEnv;
	platform?: NodeJS.Platform;
	uid?: number;
}

function readCliFlagValue(argv: readonly string[], flag: string): string | undefined {
	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i];
		if (arg === flag && i + 1 < argv.length) {
			const val = argv[i + 1]?.trim();
			if (val) return val;
		} else if (arg.startsWith(`${flag}=`)) {
			const val = arg.slice(flag.length + 1).trim();
			if (val) return val;
		}
	}
	return undefined;
}

/**
 * Resolve the bridge IPC endpoint with cross-platform precedence:
 * 1. Explicit argument
 * 2. CLI flag (`--socket` / `--pipe`)
 * 3. Platform-specific env alias (`PA_BRIDGE_SOCKET` on POSIX / `PA_BRIDGE_PIPE` on Windows)
 * 4. Canonical env var (`PA_GUI_PIPE`)
 * 5. Platform default (`\\.\pipe\prime-agent-gui-desktop` on Windows, `<PA_DESKTOP_RUNTIME_DIR>/gui.sock` on POSIX)
 */
export function resolvePipePath(explicit?: string, options?: ResolvePipePathOptions): string {
	const argv = options?.argv ?? process.argv;
	const env = options?.env ?? process.env;
	const platform = options?.platform ?? process.platform;
	const uid = options?.uid ?? getCurrentUid();

	const cliSocket = readCliFlagValue(argv, "--socket");
	const cliPipe = readCliFlagValue(argv, "--pipe");
	const platformEnv = platform === "win32" ? env.PA_BRIDGE_PIPE?.trim() : env.PA_BRIDGE_SOCKET?.trim();
	const chosen = explicit?.trim() || cliSocket || cliPipe || platformEnv || env.PA_GUI_PIPE?.trim();
	if (chosen) {
		return normalizeEndpointName(chosen, platform, undefined, env, uid);
	}
	return resolveDesktopBridgeEndpoint(platform, env, uid);
}

function writePipeFileAtomic(pipeFile: string, endpoint: string): void {
	const isPosix = process.platform !== "win32";
	const dir = dirname(pipeFile);
	mkdirSync(dir, { recursive: true, ...(isPosix ? { mode: 0o700 } : {}) });
	const tmp = `${pipeFile}.${process.pid}.${randomUUID().slice(0, 8)}.tmp`;
	try {
		writeFileSync(tmp, endpoint, { encoding: "utf8", ...(isPosix ? { mode: 0o600 } : {}) });
		if (isPosix) {
			chmodSync(tmp, 0o600);
		}
		renameSync(tmp, pipeFile);
	} catch (err) {
		try { unlinkSync(tmp); } catch { /* ignore */ }
		throw err;
	}
}

async function probeUnixSocket(socketPath: string, timeoutMs = SOCKET_PROBE_TIMEOUT_MS): Promise<"missing" | "stale" | "alive"> {
	let st: ReturnType<typeof lstatSync>;
	try {
		st = lstatSync(socketPath);
	} catch (err) {
		if ((err as NodeJS.ErrnoException)?.code === "ENOENT") return "missing";
		throw err;
	}
	if (!st.isSocket()) {
		throw new Error(`Refusing to bind Unix socket over non-socket path: ${socketPath}`);
	}
	return new Promise<"stale" | "alive">((resolveProbe, rejectProbe) => {
		const sock = createConnection(socketPath);
		let settled = false;
		const finish = (outcome: "stale" | "alive", err?: Error) => {
			if (settled) return;
			settled = true;
			clearTimeout(timer);
			sock.removeAllListeners();
			sock.destroy();
			if (err) rejectProbe(err);
			else resolveProbe(outcome);
		};
		const timer = setTimeout(() => {
			// A live server with a stalled accept queue won't ECONNREFUSED; fail safe as alive.
			finish("alive");
		}, timeoutMs);
		if (typeof timer.unref === "function") timer.unref();
		sock.once("connect", () => finish("alive"));
		sock.once("error", (err: NodeJS.ErrnoException) => {
			if (err.code === "ECONNREFUSED" || err.code === "ENOENT") {
				finish("stale");
			} else {
				finish("alive", err);
			}
		});
	});
}

export class GuiHostServer {
	readonly pipePath: string;
	readonly bridge: DaemonBridge;
	private readonly server: Server;
	private readonly clients = new Set<ClientConnection>();
	private readonly defaultTimeoutMs: number;
	readonly relay = new GuiCommandRelay();
	private listeningPromise: Promise<void> | undefined;
	private boundSocketIdentity: { dev: number; ino: number } | undefined;
	private writtenPipeFile: string | undefined;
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
		this.listeningPromise = this.startInternal().catch((err) => {
			this.listeningPromise = undefined;
			throw err;
		});
		return this.listeningPromise;
	}

	private async startInternal(): Promise<void> {
		const isPosix = process.platform !== "win32";
		if (isPosix) {
			validateUnixSocketPathLength(this.pipePath, process.platform);
			ensurePrivateSocketDir(this.pipePath, process.platform);
			const state = await probeUnixSocket(this.pipePath, SOCKET_PROBE_TIMEOUT_MS);
			if (state === "alive") {
				const err = new Error(`Another gui-host instance is already listening at ${this.pipePath}`) as NodeJS.ErrnoException;
				err.code = "EADDRINUSE";
				throw err;
			}
			if (state === "stale") {
				try {
					unlinkSync(this.pipePath);
				} catch (err) {
					if ((err as NodeJS.ErrnoException)?.code !== "ENOENT") throw err;
				}
			}
		}

		await new Promise<void>((resolveListen, rejectListen) => {
			const onError = (error: Error) => {
				rejectListen(error);
			};
			this.server.once("error", onError);
			this.server.listen(this.pipePath, () => {
				this.server.off("error", onError);
				try {
					if (isPosix) {
						chmodSync(this.pipePath, 0o600);
						const st = statSync(this.pipePath);
						this.boundSocketIdentity = { dev: st.dev, ino: st.ino };
					}
				} catch (err) {
					this.server.close(() => rejectListen(err instanceof Error ? err : new Error(String(err))));
					return;
				}
				const pipeFile = process.env.PA_GUI_PIPE_FILE?.trim();
				if (pipeFile) {
					try {
						writePipeFileAtomic(pipeFile, this.pipePath);
						this.writtenPipeFile = pipeFile;
					} catch {
						// non-fatal
					}
				}
				// Machine-readable discovery line on stdout for the parent process.
				const transport = process.platform === "win32" ? "named_pipe" : "unix";
				process.stdout.write(
					`${JSON.stringify({ event: "gui_host.listening", pipe: this.pipePath, transport, pid: process.pid })}\n`,
				);
				resolveListen();
			});
		});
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
			writeLine: (text: string) => this.enqueueWrite(client, text),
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

	/**
	 * Synchronously unlink the owned Unix domain socket (verifying `{ dev, ino }`)
	 * and `PA_GUI_PIPE_FILE`. Idempotent; safe to call both before `bridge.dispose()`
	 * and from a force-exit timeout so a stalled dispose never leaks stale sockets.
	 */
	cleanupSocketFilesSync(): void {
		if (process.platform !== "win32" && this.boundSocketIdentity) {
			const identity = this.boundSocketIdentity;
			this.boundSocketIdentity = undefined;
			try {
				const st = lstatSync(this.pipePath);
				if (st.isSocket() && st.dev === identity.dev && st.ino === identity.ino) {
					unlinkSync(this.pipePath);
				}
			} catch {
				// ignore already-removed socket
			}
		}
		const pipeFile = this.writtenPipeFile ?? process.env.PA_GUI_PIPE_FILE?.trim();
		this.writtenPipeFile = undefined;
		if (pipeFile) {
			try {
				const content = readFileSync(pipeFile, "utf8").trim();
				if (content === this.pipePath) {
					unlinkSync(pipeFile);
				}
			} catch {
				// ignore missing/unreadable pipe file
			}
		}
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
		// Unlink socket and PA_GUI_PIPE_FILE immediately before slow bridge.dispose()
		// so a stalled dispose or forceTimer exit never leaks a stale socket.
		this.cleanupSocketFilesSync();
		await this.bridge.dispose();
	}
}

export function configureDaemonLaunchArgv(): void {
	if (process.env.PA_DAEMON_USE_CURRENT_ENTRY === "1") return;
	const here = dirname(fileURLToPath(import.meta.url));
	const cliEntry = resolveBundledCliEntry(here, process.env);
	if (cliEntry) {
		// ensureInteractiveDaemonRunning() spawns process.execPath [...execArgv, process.argv[1], "--mode", "daemon", ...].
		// Point argv[1] at the official CLI and clear node/tsx execArgv flags that only apply to TS sources.
		process.argv[1] = cliEntry;
		process.execArgv = [];
	}
}

export interface ParentExitWatchdogOptions {
	env?: NodeJS.ProcessEnv;
	intervalMs?: number;
	isPidAlive?: (pid: number) => boolean;
	stdin?: NodeJS.ReadableStream & { readableEnded?: boolean; destroyed?: boolean };
	onParentExit: (reason: "parent_pid_gone" | "stdin_eof") => void;
}

export function defaultIsPidAlive(pid: number): boolean {
	try {
		process.kill(pid, 0);
		return true;
	} catch (error) {
		const code = (error as NodeJS.ErrnoException | undefined)?.code;
		if (code === "ESRCH") return false;
		// EPERM or other non-ESRCH errors indicate the process still exists.
		return true;
	}
}

export function parseParentWatchdogPid(env: NodeJS.ProcessEnv = process.env): number | undefined {
	const raw = env.PA_DESKTOP_PARENT_PID?.trim() || env.PA_PARENT_PID?.trim();
	if (!raw || !/^\d+$/.test(raw)) return undefined;
	const pid = Number.parseInt(raw, 10);
	return Number.isSafeInteger(pid) && pid > 1 ? pid : undefined;
}

/**
 * Watch for parent desktop process exit so `gui-host` never leaks as an orphan on normal quit or crash.
 * - When `PA_DESKTOP_PARENT_PID` (or `PA_PARENT_PID`) is a valid integer > 1, polls `process.kill(pid, 0)`
 *   on a lightweight interval and triggers `onParentExit("parent_pid_gone")` when `ESRCH` is observed.
 * - When `PA_DESKTOP_EXIT_ON_STDIN_EOF=1` is set, also triggers `onParentExit("stdin_eof")` on stdin end/close.
 * Both mechanisms are opt-in via environment variables so standalone and unit-test runs remain unaffected.
 */
export function installParentExitWatchdog(options: ParentExitWatchdogOptions): () => void {
	const env = options.env ?? process.env;
	const parentPid = parseParentWatchdogPid(env);
	const rawStdinFlag = env.PA_DESKTOP_EXIT_ON_STDIN_EOF?.trim().toLowerCase();
	const exitOnStdinEof = rawStdinFlag === "1" || rawStdinFlag === "true";

	let disposed = false;
	let triggered = false;
	let intervalTimer: ReturnType<typeof setInterval> | undefined;
	let cleanupStdin: (() => void) | undefined;

	const dispose = () => {
		if (disposed) return;
		disposed = true;
		if (intervalTimer !== undefined) {
			clearInterval(intervalTimer);
			intervalTimer = undefined;
		}
		if (cleanupStdin) {
			cleanupStdin();
			cleanupStdin = undefined;
		}
	};

	const trigger = (reason: "parent_pid_gone" | "stdin_eof") => {
		if (disposed || triggered) return;
		triggered = true;
		dispose();
		options.onParentExit(reason);
	};

	if (parentPid !== undefined) {
		const isPidAlive = options.isPidAlive ?? defaultIsPidAlive;
		const intervalMs = Math.max(50, options.intervalMs ?? 2_000);
		const checkParent = () => {
			if (disposed || triggered) return;
			if (!isPidAlive(parentPid)) {
				trigger("parent_pid_gone");
			}
		};
		intervalTimer = setInterval(checkParent, intervalMs);
		if (typeof intervalTimer.unref === "function") intervalTimer.unref();
		queueMicrotask(checkParent);
	}

	if (exitOnStdinEof) {
		const stdin = options.stdin ?? process.stdin;
		if (stdin.readableEnded || stdin.destroyed) {
			queueMicrotask(() => trigger("stdin_eof"));
		} else {
			const onEndOrClose = () => trigger("stdin_eof");
			const onError = () => {
				// Pipe EOF on Windows can emit an error right before close; avoid unhandled 'error'.
			};
			stdin.on("end", onEndOrClose);
			stdin.on("close", onEndOrClose);
			stdin.on("error", onError);
			stdin.resume();
			cleanupStdin = () => {
				stdin.off("end", onEndOrClose);
				stdin.off("close", onEndOrClose);
				stdin.off("error", onError);
				try { stdin.pause(); } catch { /* ignore */ }
			};
		}
	}

	return dispose;
}

export async function main(): Promise<void> {
	configureDaemonLaunchArgv();
	const host = new GuiHostServer();
	await host.start();
	let shuttingDown = false;
	let disposeWatchdog: (() => void) | undefined;
	const shutdown = () => {
		if (shuttingDown) return;
		shuttingDown = true;
		disposeWatchdog?.();
		disposeWatchdog = undefined;
		const forceTimer = setTimeout(() => {
			host.cleanupSocketFilesSync();
			process.exit(0);
		}, 3_000);
		if (typeof forceTimer.unref === "function") forceTimer.unref();
		void host.stop().finally(() => {
			clearTimeout(forceTimer);
			process.exit(0);
		});
	};
	process.on("SIGINT", shutdown);
	process.on("SIGTERM", shutdown);
	if (process.platform !== "win32") {
		process.on("SIGHUP", shutdown);
	}
	disposeWatchdog = installParentExitWatchdog({
		env: process.env,
		onParentExit: () => shutdown(),
	});
	process.on("unhandledRejection", (reason) => {
		process.stderr.write(`[gui-host] unhandled rejection: ${reason instanceof Error ? reason.stack ?? reason.message : String(reason)}\n`);
	});
}

export function isDirectEntryModule(metaUrl: string, argv1: string | undefined): boolean {
	if (!argv1) return false;
	const resolvedArgv = resolve(argv1);
	const metaPath = fileURLToPath(metaUrl);
	try {
		return realpathSync(metaPath) === realpathSync(resolvedArgv);
	} catch {
		return resolve(metaPath) === resolvedArgv || metaUrl === pathToFileURL(resolvedArgv).href;
	}
}

if (isDirectEntryModule(import.meta.url, process.argv[1])) {
	void main().catch((error) => {
		process.stderr.write(`[gui-host] fatal: ${error instanceof Error ? error.stack ?? error.message : String(error)}\n`);
		process.exit(1);
	});
}
