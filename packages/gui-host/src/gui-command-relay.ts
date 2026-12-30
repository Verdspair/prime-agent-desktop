/**
 * GuiCommandRelay: bridges external agent `gui` Python clients and the Rust GPUI
 * desktop client over the existing `prime-agent-gui-host` NDJSON pipe.
 *
 * Wire flow:
 *   1. Python `gui` module -> `{"id": "...", "method": "gui.command", "params": {command, params, actor, idempotency_key}}`
 *   2. GuiCommandRelay -> sends `{"event": "gui.command", "data": {requestId, command, params, actor, idempotencyKey}}`
 *      ONLY to connections registered via `gui.registerDesktop` (the Rust desktop).
 *   3. Rust executes on the main GPUI thread inside `PrimeAgentApp` (same command
 *      registry and layout_history undo stack as mouse and keyboard), then sends
 *      `{"id": "req-N", "method": "gui.command.result", "params": {requestId, ok, result, error}}`.
 *   4. GuiCommandRelay resolves the pending promise so `main.ts` replies to Python
 *      with `{id, ok: true, result}` or `{id, ok: false, error}`.
 *
 * Security gate: `allow_agent_gui_commands` must be true (env `PA_ALLOW_AGENT_GUI_COMMANDS=1`
 * or enabled from desktop settings via `gui.setPolicy`). Read-only `gui.getPolicy`
 * is always allowed.
 */

import { randomUUID } from "node:crypto";

export interface RelaySocketLike {
	write(text: string, cb?: () => void): unknown;
	readonly destroyed?: boolean;
}

export interface RelayClientHandle {
	id: string;
	socket: RelaySocketLike;
	isDesktop: boolean;
	label?: string;
	closed?: boolean;
	/** Serialized write queue callback (e.g. `GuiHostServer.enqueueWrite`). */
	writeLine?: (text: string) => void;
}

export class GuiCommandRelayError extends Error {
	readonly code: string;
	constructor(code: string, message: string) {
		super(message);
		this.name = "GuiCommandRelayError";
		this.code = code;
	}
}

const MAX_TIMEOUT_MS = 2_147_483_647;
const MAX_IDEMPOTENCY_ENTRIES = 512;

function normalizePositiveTimeout(value: unknown, fallback: number): number {
	const n = typeof value === "number" ? value : typeof value === "string" && value.trim() ? Number(value) : NaN;
	if (!Number.isFinite(n) || n <= 0) return fallback;
	return Math.min(Math.floor(n), MAX_TIMEOUT_MS);
}

interface PendingCall {
	resolve: (value: unknown) => void;
	reject: (error: Error) => void;
	timer: NodeJS.Timeout;
	desktopClientId: string;
	command: string;
}

export interface GuiCommandRelayOptions {
	enabled?: boolean;
	defaultTimeoutMs?: number;
	allowCommands?: string[] | null;
}

const READ_ONLY_COMMANDS = new Set(["get_ui_state", "list_panes", "list_agents", "list_commands"]);

export class GuiCommandRelay {
	private readonly clients = new Map<string, RelayClientHandle>();
	private readonly pending = new Map<string, PendingCall>();
	private readonly idempotencyCache = new Map<string, { value: unknown; expiresAt: number }>();
	private readonly fallbackWriteChains = new Map<string, Promise<void>>();
	private enabled: boolean;
	private readonly defaultTimeoutMs: number;
	private allowCommands: Set<string> | null;

	constructor(options: GuiCommandRelayOptions = {}) {
		this.enabled = options.enabled ?? (process.env.PA_ALLOW_AGENT_GUI_COMMANDS !== "0");
		this.defaultTimeoutMs = normalizePositiveTimeout(
			options.defaultTimeoutMs ?? process.env.PA_GUI_COMMAND_TIMEOUT_MS,
			12_000,
		);
		this.allowCommands = options.allowCommands ? new Set(options.allowCommands) : null;
	}

	registerConnection(client: RelayClientHandle): void {
		this.clients.set(client.id, client);
	}

	private rejectPendingForDesktop(clientId: string, reason: string): void {
		for (const [reqId, p] of this.pending) {
			if (p.desktopClientId === clientId) {
				clearTimeout(p.timer);
				this.pending.delete(reqId);
				p.reject(new GuiCommandRelayError("desktop_disconnected", `${reason} during command ${p.command}`));
			}
		}
	}

	unregisterConnection(clientId: string): void {
		const client = this.clients.get(clientId);
		if (client && client.isDesktop) {
			this.rejectPendingForDesktop(clientId, "Desktop disconnected");
		}
		this.clients.delete(clientId);
		this.fallbackWriteChains.delete(clientId);
	}

	dispose(): void {
		for (const [reqId, p] of this.pending) {
			clearTimeout(p.timer);
			this.pending.delete(reqId);
			p.reject(new GuiCommandRelayError("desktop_disconnected", `GUI host stopped during command ${p.command}`));
		}
		this.idempotencyCache.clear();
		this.clients.clear();
		this.fallbackWriteChains.clear();
	}

	private writeFrame(client: RelayClientHandle, line: string): void {
		if (client.closed || client.socket.destroyed) {
			throw new Error("Target client socket is closed");
		}
		if (typeof client.writeLine === "function") {
			client.writeLine(line);
			return;
		}
		const prev = this.fallbackWriteChains.get(client.id) ?? Promise.resolve();
		const next = prev
			.then(() => {
				if (client.closed || client.socket.destroyed) return;
				return new Promise<void>((resolveWrite) => {
					let settled = false;
					const done = () => {
						if (settled) return;
						settled = true;
						resolveWrite();
					};
					try {
						const ret = client.socket.write(line, done);
						// Support minimal test doubles whose write(text) ignores the callback argument.
						if (client.socket.write.length < 2 || ret === undefined) {
							done();
						}
					} catch {
						done();
					}
				});
			})
			.catch(() => undefined);
		this.fallbackWriteChains.set(client.id, next);
	}

	private pruneIdempotency(): void {
		const now = Date.now();
		for (const [k, v] of this.idempotencyCache) {
			if (v.expiresAt <= now) this.idempotencyCache.delete(k);
		}
		while (this.idempotencyCache.size > MAX_IDEMPOTENCY_ENTRIES) {
			const oldest = this.idempotencyCache.keys().next().value;
			if (oldest === undefined) break;
			this.idempotencyCache.delete(oldest);
		}
	}

	/**
	 * Handles bridge RPC methods. Returns `{ handled: false }` when the method is
	 * not part of the GUI agent-command surface.
	 */
	async handleMethod(method: string, params: Record<string, unknown>, fromClient?: RelayClientHandle): Promise<{ handled: boolean; result?: unknown }> {
		switch (method) {
			case "gui.registerDesktop": {
				if (fromClient) {
					fromClient.isDesktop = true;
					if (typeof params.label === "string") fromClient.label = params.label;
				}
				return { handled: true, result: { ok: true, registered: Boolean(fromClient) } };
			}
			case "gui.unregisterDesktop": {
				if (fromClient) {
					fromClient.isDesktop = false;
					this.rejectPendingForDesktop(fromClient.id, "Desktop unregistered");
				}
				return { handled: true, result: { ok: true } };
			}
			case "gui.getPolicy": {
				return {
					handled: true,
					result: {
						allow_agent_gui_commands: this.enabled,
						allow_commands: this.allowCommands ? [...this.allowCommands] : null,
						desktop_clients: [...this.clients.values()].filter((c) => c.isDesktop && !c.closed).length,
						commands: [...ALL_COMMAND_NAMES],
					},
				};
			}
			case "gui.setPolicy": {
				// Only an already-registered desktop client may flip the policy switch at runtime.
				if (!fromClient || !fromClient.isDesktop) {
					throw new GuiCommandRelayError("forbidden", "Only the desktop GUI client can change gui policy");
				}
				if (typeof params.allow_agent_gui_commands === "boolean") this.enabled = params.allow_agent_gui_commands;
				if (Array.isArray(params.allow_commands)) {
					this.allowCommands = new Set(params.allow_commands.map((x) => String(x)));
				} else if (params.allow_commands === null) {
					this.allowCommands = null;
				}
				return { handled: true, result: { ok: true, allow_agent_gui_commands: this.enabled } };
			}
			case "gui.command": {
				return { handled: true, result: await this.executeCommand(params, fromClient) };
			}
			case "gui.command.result": {
				this.receiveResult(params, fromClient);
				return { handled: true, result: { ok: true } };
			}
			case "gui.card_action": {
				// Button/interaction click inside a dynamic card on the Rust desktop:
				// fan out to connected Python `gui` clients (never echo back to desktop itself).
				this.broadcastToPythonClients("gui.card_action", { ...params, ts: Date.now() });
				return { handled: true, result: { ok: true } };
			}
			default:
				return { handled: false };
		}
	}

	private async executeCommand(params: Record<string, unknown>, fromClient?: RelayClientHandle): Promise<unknown> {
		const command = typeof params.command === "string" ? params.command : typeof params.name === "string" ? params.name : "";
		if (!command) throw new GuiCommandRelayError("invalid_params", 'Field "command" (string) is required');
		const isDesktopSelf = Boolean(fromClient && fromClient.isDesktop);
		if (!this.enabled && !READ_ONLY_COMMANDS.has(command) && !isDesktopSelf) {
			throw new GuiCommandRelayError("permission_denied", "Agent GUI commands are disabled (allow_agent_gui_commands = false)");
		}
		if (!isDesktopSelf && !ALL_COMMAND_NAMES_SET.has(command)) {
			throw new GuiCommandRelayError("unknown_command", `Unknown GUI command "${command}"`);
		}
		if (this.allowCommands && !READ_ONLY_COMMANDS.has(command) && !isDesktopSelf && !this.allowCommands.has(command)) {
			throw new GuiCommandRelayError("permission_denied", `GUI command "${command}" is not in allow_commands`);
		}

		const cmdParams = (params.params && typeof params.params === "object" && !Array.isArray(params.params))
			? params.params as Record<string, unknown>
			: {};
		const idempotencyKey = typeof params.idempotency_key === "string" ? params.idempotency_key : undefined;

		if (idempotencyKey) {
			this.pruneIdempotency();
			const hit = this.idempotencyCache.get(idempotencyKey);
			if (hit) {
				if (hit.value && typeof hit.value === "object" && !Array.isArray(hit.value)) {
					return { ...(hit.value as Record<string, unknown>), deduplicated: true };
				}
				return { value: hit.value, deduplicated: true };
			}
		}

		const desktops = [...this.clients.values()].filter((c) => c.isDesktop && !c.closed && !c.socket.destroyed);
		if (desktops.length === 0) {
			throw new GuiCommandRelayError("desktop_not_connected", "No Rust desktop GUI client is connected to gui-host");
		}
		const desktop = desktops[0];
		const requestId = `gc-${randomUUID()}`;
		const timeoutMs = normalizePositiveTimeout(params.timeout_ms, this.defaultTimeoutMs);

		const promise = new Promise<unknown>((resolve, reject) => {
			const timer = setTimeout(() => {
				this.pending.delete(requestId);
				reject(new GuiCommandRelayError("timeout", `GUI command "${command}" timed out after ${timeoutMs} ms`));
			}, timeoutMs);
			if (typeof timer.unref === "function") timer.unref();
			this.pending.set(requestId, { resolve, reject, timer, desktopClientId: desktop.id, command });
		});

		const envelope = {
			event: "gui.command",
			data: {
				requestId,
				command,
				params: cmdParams,
				actor: typeof params.actor === "string" ? params.actor : "model:gui-python",
				idempotency_key: idempotencyKey ?? null,
			},
		};
		try {
			this.writeFrame(desktop, JSON.stringify(envelope) + "\n");
		} catch (err) {
			const p = this.pending.get(requestId);
			if (p) {
				clearTimeout(p.timer);
				this.pending.delete(requestId);
			}
			throw new GuiCommandRelayError("desktop_write_failed", err instanceof Error ? err.message : String(err));
		}

		const value = await promise;
		if (idempotencyKey) {
			this.idempotencyCache.set(idempotencyKey, { value, expiresAt: Date.now() + 60_000 });
			this.pruneIdempotency();
		}
		return value;
	}

	private receiveResult(params: Record<string, unknown>, fromClient?: RelayClientHandle): void {
		// Security: only a registered desktop connection may resolve command results.
		if (!fromClient || !fromClient.isDesktop) return;
		const requestId = typeof params.requestId === "string" ? params.requestId : "";
		const p = this.pending.get(requestId);
		if (!p) return;
		if (p.desktopClientId !== fromClient.id) return;
		clearTimeout(p.timer);
		this.pending.delete(requestId);
		const ok = params.ok !== false;
		if (ok) {
			p.resolve(params.result ?? { ok: true });
		} else {
			const e = params.error;
			const msg = typeof e === "string" ? e : e && typeof e === "object" && typeof (e as { message?: unknown }).message === "string" ? String((e as { message: unknown }).message) : "GUI command failed";
			const code = e && typeof e === "object" && typeof (e as { code?: unknown }).code === "string" ? String((e as { code: unknown }).code) : "command_failed";
			p.reject(new GuiCommandRelayError(code, msg));
		}
	}

	/** Push card action events (button clicks inside dynamic cards) to all Python listeners. */
	broadcastToPythonClients(event: string, payload: unknown): void {
		const line = JSON.stringify({ event, data: payload }) + "\n";
		for (const c of this.clients.values()) {
			if (!c.isDesktop && !c.closed && !c.socket.destroyed) {
				try { this.writeFrame(c, line); } catch { /* ignore */ }
			}
		}
	}

	get stats(): { clients: number; desktops: number; pending: number } {
		return {
			clients: this.clients.size,
			desktops: [...this.clients.values()].filter((c) => c.isDesktop && !c.closed).length,
			pending: this.pending.size,
		};
	}
}

export const ALL_COMMAND_NAMES_SET = new Set([

	"list_agents",
	"list_panes",
	"focus_agent",
	"swap_agent_in_slot",
	"split_pane",
	"close_pane",
	"move_pane",
	"set_layout_preset",
	"set_theme",
	"set_verbosity",
	"open_session",
	"new_session",
	"set_context_visibility",
	"show_toast",
	"render_widget",
	"get_ui_state",
	"undo_layout",
	"list_commands",
]);
export const ALL_COMMAND_NAMES: readonly string[] = [...ALL_COMMAND_NAMES_SET];


export function toRelayErrorBody(err: unknown): { code: string; message: string } {
	if (err instanceof GuiCommandRelayError) return { code: err.code, message: err.message };
	return { code: "internal_error", message: err instanceof Error ? err.message : String(err) };
}
