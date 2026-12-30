import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter as pathDelimiter, posix as posixPath } from "node:path";
import { StringDecoder } from "node:string_decoder";
import { ensureKernelPython } from "../../coding-agent/src/core/kernel/bootstrap.js";
import type { OutputImage } from "./protocol.js";
import { isRecord } from "./protocol.js";

/**
 * Merge extra PYTHONPATH entries ahead of an inherited PYTHONPATH using `path.delimiter`,
 * deduplicating entries without clobbering user/environment paths.
 */
export function mergePythonPath(
	extraPaths: readonly (string | undefined)[],
	existingPythonPath?: string,
	delimiter: string = pathDelimiter,
): string | undefined {
	const merged: string[] = [];
	const seen = new Set<string>();
	const addPart = (raw: string | undefined) => {
		if (!raw) return;
		for (const part of raw.split(delimiter)) {
			const trimmed = part.trim();
			if (!trimmed || seen.has(trimmed)) continue;
			seen.add(trimmed);
			merged.push(trimmed);
		}
	};
	for (const p of extraPaths) addPart(p);
	addPart(existingPythonPath);
	return merged.length > 0 ? merged.join(delimiter) : undefined;
}

/**
 * Return common macOS/Linux directories containing a `uv` binary that are not yet in `PATH`
 * (critical when launched from macOS Finder/Dock with minimal `/usr/bin:/bin` PATH).
 */
export function findFallbackUvDirs(
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	homeDir: string = homedir(),
	existsFn: (p: string) => boolean = existsSync,
): string[] {
	if (platform === "win32") return [];
	const existing = new Set(
		(env.PATH ?? "")
			.split(":")
			.map((d) => d.trim())
			.filter(Boolean),
	);
	const candidates = [
		"/opt/homebrew/bin",
		"/usr/local/bin",
		posixPath.join(homeDir, ".local", "bin"),
		posixPath.join(homeDir, ".cargo", "bin"),
	];
	const found: string[] = [];
	for (const dir of candidates) {
		if (existing.has(dir)) continue;
		if (existsFn(posixPath.join(dir, "uv"))) {
			found.push(dir);
		}
	}
	return found;
}

/** Return `PATH` augmented with any discovered fallback `uv` directories on POSIX. */
export function augmentPathWithFallbackUv(
	platform: NodeJS.Platform = process.platform,
	env: NodeJS.ProcessEnv = process.env,
	homeDir: string = homedir(),
	existsFn: (p: string) => boolean = existsSync,
): string | undefined {
	const extra = findFallbackUvDirs(platform, env, homeDir, existsFn);
	if (extra.length === 0) return env.PATH;
	const current = env.PATH?.trim();
	return current ? `${current}:${extra.join(":")}` : extra.join(":");
}

function signalProcessGroupOrChild(child: ChildProcessWithoutNullStreams, signal: NodeJS.Signals): void {
	if (process.platform !== "win32" && typeof child.pid === "number" && child.pid > 0) {
		try {
			process.kill(-child.pid, signal);
			return;
		} catch {
			// Fall back to signaling the direct child if not a process group leader.
		}
	}
	try {
		child.kill(signal);
	} catch {
		// Ignore already-exited child.
	}
}

function waitForChildExit(child: ChildProcessWithoutNullStreams, timeoutMs: number): Promise<boolean> {
	if (child.exitCode !== null || child.signalCode !== null) return Promise.resolve(true);
	if (timeoutMs <= 0) return Promise.resolve(false);
	return new Promise<boolean>((resolveWait) => {
		let settled = false;
		const finish = (exited: boolean) => {
			if (settled) return;
			settled = true;
			clearTimeout(timer);
			child.off("exit", onExit);
			child.off("close", onExit);
			resolveWait(exited);
		};
		const onExit = () => finish(true);
		const timer = setTimeout(() => finish(child.exitCode !== null || child.signalCode !== null), timeoutMs);
		if (typeof timer.unref === "function") timer.unref();
		child.once("exit", onExit);
		child.once("close", onExit);
	});
}

interface KernelFrame {
	event: string;
	id?: string | null;
	[key: string]: unknown;
}

export interface RawCellOutput {
	stdout: string;
	stderr: string;
	resultRepr?: string;
	displays: Record<string, unknown>[];
	images: OutputImage[];
	durationMs: number;
	error?: string;
}

interface PendingCell {
	resolve: (value: RawCellOutput) => void;
	reject: (error: Error) => void;
	stdout: string[];
	stderr: string[];
	displays: Record<string, unknown>[];
	resultRepr?: string;
	error?: string;
	startedAt: number;
	mergesStdinImages: boolean;
}

/**
 * Direct client for `python -m rlm.repl` (protocol version 3).
 * Used only for GUI Python cell execution and namespace inspection when the
 * target daemon has no native python.exec / inspect RPC command.
 */
interface PendingRestore {
	id: string;
	resolve: (value: { restored: string[] }) => void;
	reject: (error: Error) => void;
}

export class DirectReplKernel {
	private child: ChildProcessWithoutNullStreams | undefined;
	private stdoutDecoder = new StringDecoder("utf8");
	private stderrDecoder = new StringDecoder("utf8");
	private buffer = "";
	private readyPromise: Promise<void> | undefined;
	private readyResolve: (() => void) | undefined;
	private readyReject: ((error: Error) => void) | undefined;
	private readonly pending = new Map<string, PendingCell>();
	private readonly pendingRestores = new Map<string, PendingRestore>();
	private startPromise: Promise<void> | undefined;
	private closed = false;
	private tail: Promise<unknown> = Promise.resolve();

	constructor(
		private readonly options: {
			pythonPath?: string;
			cwd?: string;
			pythonPathEnv?: string;
			shutdownGraceMs?: number;
			shutdownKillMs?: number;
		},
	) {}

	get isRunning(): boolean {
		return this.child !== undefined && this.child.exitCode === null && !this.closed;
	}

	async start(): Promise<void> {
		if (this.isRunning && this.readyPromise) return this.readyPromise;
		if (this.startPromise) return this.startPromise;
		this.startPromise = this.spawnKernel().finally(() => {
			this.startPromise = undefined;
		});
		return this.startPromise;
	}

	private async spawnKernel(): Promise<void> {
		const resolved = await this.resolvePython();
		const python = resolved.python;
		const extraPaths = [this.options.pythonPathEnv].filter((p): p is string => Boolean(p));
		const mergedPythonPath = mergePythonPath(extraPaths, process.env.PYTHONPATH);
		const requestedCwd = this.options.cwd && existsSync(this.options.cwd) ? this.options.cwd : process.cwd();
		const child = spawn(python, ["-m", "rlm.repl"], {
			cwd: requestedCwd,
			env: {
				...process.env,
				...(mergedPythonPath ? { PYTHONPATH: mergedPythonPath } : {}),
				PYTHONUTF8: "1",
				PYTHONIOENCODING: "utf-8",
				PRIME_AGENT_KERNEL_OWNER_PID: String(process.pid),
			},
			stdio: ["pipe", "pipe", "pipe"],
			windowsHide: true,
			detached: process.platform !== "win32",
		});
		this.child = child;
		this.stdoutDecoder = new StringDecoder("utf8");
		this.stderrDecoder = new StringDecoder("utf8");
		this.buffer = "";
		this.closed = false;
		this.readyPromise = new Promise<void>((res, rej) => {
			this.readyResolve = res;
			this.readyReject = rej;
		});

		child.stdin.on("error", () => undefined);
		child.stdout.on("data", (chunk: Buffer) => {
			if (this.child !== child) return;
			this.onData(chunk);
		});
		child.stderr.on("data", (chunk: Buffer) => {
			if (this.child !== child) return;
			const text = this.stderrDecoder.write(chunk);
			if (text) {
				for (const cell of this.pending.values()) cell.stderr.push(text);
			}
		});
		child.on("error", (error) => {
			if (this.child !== child) return;
			this.child = undefined;
			this.readyPromise = undefined;
			this.failAll(error);
		});
		child.on("exit", (code, signal) => {
			if (this.child !== child) return;
			const trailingErr = this.stderrDecoder.end();
			if (trailingErr) {
				for (const cell of this.pending.values()) cell.stderr.push(trailingErr);
			}
			const trailingOut = this.stdoutDecoder.end();
			if (trailingOut) {
				this.buffer += trailingOut;
				this.drainStdoutBuffer();
			}
			this.child = undefined;
			this.readyPromise = undefined;
			this.failAll(new Error(`Python kernel exited (code=${String(code)}, signal=${String(signal)})`));
		});

		const timer = setTimeout(() => {
			this.readyReject?.(new Error("Timed out waiting for rlm.repl ready event"));
		}, 30_000);
		if (typeof timer.unref === "function") timer.unref();
		try {
			await this.readyPromise;
		} catch (err) {
			if (this.child === child) {
				this.child = undefined;
				this.readyPromise = undefined;
				this.readyResolve = undefined;
				this.readyReject = undefined;
				void this.terminateChild(child, 0, this.options.shutdownKillMs ?? 1500);
			}
			throw err;
		} finally {
			clearTimeout(timer);
		}
	}

	private async resolvePython(): Promise<{ python: string }> {
		if (this.options.pythonPath) return { python: this.options.pythonPath };
		if (process.env.PA_PYTHON_PATH) return { python: process.env.PA_PYTHON_PATH };
		// On macOS/Linux (e.g. Finder/Dock launch), augment PATH with common Homebrew/Cargo/local uv dirs.
		if (process.platform !== "win32") {
			const augmented = augmentPathWithFallbackUv();
			if (augmented && augmented !== process.env.PATH) {
				process.env.PATH = augmented;
			}
		}
		// Use the official kernel bootstrap so pyvenv.cfg, runtime version, and dependencies match Prime Agent.
		const python = await ensureKernelPython();
		return { python };
	}

	private async terminateChild(child: ChildProcessWithoutNullStreams, graceMs: number, killMs: number): Promise<void> {
		try {
			child.stdin.end();
		} catch {
			// Ignore already-closed stdin.
		}
		if (await waitForChildExit(child, graceMs)) return;
		if (process.platform === "win32") {
			try {
				child.kill();
			} catch {
				/* ignore */
			}
			await waitForChildExit(child, killMs);
			return;
		}
		signalProcessGroupOrChild(child, "SIGTERM");
		if (await waitForChildExit(child, killMs)) return;
		signalProcessGroupOrChild(child, "SIGKILL");
	}

	private onData(chunk: Buffer): void {
		this.buffer += this.stdoutDecoder.write(chunk);
		this.drainStdoutBuffer();
	}

	private drainStdoutBuffer(): void {
		let idx = this.buffer.indexOf("\n");
		while (idx !== -1) {
			const line = this.buffer.slice(0, idx).replace(/\r$/, "");
			this.buffer = this.buffer.slice(idx + 1);
			if (line.trim()) {
				try {
					const frame = JSON.parse(line) as KernelFrame;
					this.handleFrame(frame);
				} catch {
					// Ignore non-protocol noise on fd 1.
				}
			}
			idx = this.buffer.indexOf("\n");
		}
	}

	private handleFrame(frame: KernelFrame): void {
		if (frame.event === "done" && frame.id != null) {
			const restore = this.pendingRestores.get(String(frame.id));
			if (restore) {
				this.pendingRestores.delete(String(frame.id));
				restore.resolve({
					restored: Array.isArray(frame.restored)
						? frame.restored.filter((x): x is string => typeof x === "string")
						: [],
				});
			}
		}
		if (frame.event === "ready") {
			this.readyResolve?.();
			return;
		}
		if (frame.id === null || frame.id === undefined) return;
		const cell = this.pending.get(String(frame.id));
		if (!cell) return;
		switch (frame.event) {
			case "stdout":
				if (typeof frame.text === "string") cell.stdout.push(frame.text);
				break;
			case "stderr":
				if (typeof frame.text === "string") cell.stderr.push(frame.text);
				break;
			case "result":
				if (typeof frame.text === "string") cell.resultRepr = frame.text;
				break;
			case "display":
				if (isRecord(frame.data)) cell.displays.push(frame.data);
				break;
			case "error": {
				const ename = typeof frame.ename === "string" ? frame.ename : "Error";
				const evalue = typeof frame.evalue === "string" ? frame.evalue : "";
				const tb = Array.isArray(frame.traceback)
					? frame.traceback.filter((x): x is string => typeof x === "string").join("\n")
					: "";
				cell.error = tb || `${ename}: ${evalue}`;
				break;
			}
			case "done": {
				this.pending.delete(String(frame.id));
				if (frame.status === "error" && !cell.error && typeof frame.reason === "string") {
					cell.error = frame.reason;
				}
				const images: OutputImage[] = [];
				for (const display of cell.displays) {
					for (const [mimeType, value] of Object.entries(display)) {
						if (mimeType.startsWith("image/") && typeof value === "string") {
							images.push({ mimeType, dataBase64: value });
						} else if (mimeType.startsWith("image/") && isRecord(value) && typeof value.base64 === "string") {
							images.push({ mimeType, dataBase64: value.base64 });
						}
					}
				}
				cell.resolve({
					stdout: cell.stdout.join(""),
					stderr: cell.stderr.join(""),
					...(cell.resultRepr !== undefined ? { resultRepr: cell.resultRepr } : {}),
					displays: cell.displays,
					images,
					durationMs: Date.now() - cell.startedAt,
					...(cell.error ? { error: cell.error } : {}),
				});
				break;
			}
		}
	}

	private failAll(error: Error): void {
		const rej = this.readyReject;
		this.readyResolve = undefined;
		this.readyReject = undefined;
		rej?.(error);
		for (const cell of this.pending.values()) cell.reject(error);
		this.pending.clear();
		for (const restore of this.pendingRestores.values()) restore.reject(error);
		this.pendingRestores.clear();
	}

	execute(code: string, timeoutMs = 60_000): Promise<RawCellOutput> {
		const run = () => this.executeNow(code, timeoutMs);
		const next = this.tail.then(run, run);
		this.tail = next.catch(() => undefined);
		return next;
	}

	private async executeNow(code: string, timeoutMs: number): Promise<RawCellOutput> {
		if (this.closed) throw new Error("Kernel bridge is closed");
		await this.start();
		const child = this.child;
		if (!child) throw new Error("Python kernel is not running");
		const id = randomUUID();
		return new Promise<RawCellOutput>((resolve, reject) => {
			const cell: PendingCell = {
				resolve,
				reject,
				stdout: [],
				stderr: [],
				displays: [],
				startedAt: Date.now(),
				mergesStdinImages: false,
			};
			const timer = setTimeout(() => {
				if (this.pending.delete(id)) {
					reject(new Error(`Python execution timed out after ${timeoutMs} ms`));
				}
			}, timeoutMs);
			if (typeof timer.unref === "function") timer.unref();
			this.pending.set(id, {
				...cell,
				resolve: (val) => {
					clearTimeout(timer);
					resolve(val);
				},
				reject: (err) => {
					clearTimeout(timer);
					reject(err);
				},
			});
			try {
				child.stdin.write(`${JSON.stringify({ type: "execute", id, code })}\n`, "utf8", (err) => {
					if (err && this.pending.delete(id)) {
						clearTimeout(timer);
						reject(err);
					}
				});
			} catch (err) {
				if (this.pending.delete(id)) {
					clearTimeout(timer);
					reject(err instanceof Error ? err : new Error(String(err)));
				}
			}
		});
	}

	restore(path: string, timeoutMs = 30_000): Promise<{ restored: string[] }> {
		const run = async () => {
			if (this.closed) throw new Error("Kernel bridge is closed");
			await this.start();
			const child = this.child;
			if (!child) throw new Error("Python kernel is not running");
			const id = randomUUID();
			return new Promise<{ restored: string[] }>((resolve, reject) => {
				const timer = setTimeout(() => {
					if (this.pendingRestores.delete(id)) {
						reject(new Error("Restore timed out"));
					}
				}, timeoutMs);
				if (typeof timer.unref === "function") timer.unref();
				this.pendingRestores.set(id, {
					id,
					resolve: (val) => {
						clearTimeout(timer);
						resolve(val);
					},
					reject: (err) => {
						clearTimeout(timer);
						reject(err);
					},
				});
				try {
					child.stdin.write(`${JSON.stringify({ type: "restore", id, path })}\n`, "utf8", (err) => {
						if (err && this.pendingRestores.delete(id)) {
							clearTimeout(timer);
							reject(err);
						}
					});
				} catch (err) {
					if (this.pendingRestores.delete(id)) {
						clearTimeout(timer);
						reject(err instanceof Error ? err : new Error(String(err)));
					}
				}
			});
		};
		const next = this.tail.then(run, run);
		this.tail = next.catch(() => undefined);
		return next;
	}

	async shutdown(): Promise<void> {
		this.closed = true;
		const child = this.child;
		this.child = undefined;
		this.readyPromise = undefined;
		this.buffer = "";
		if (!child) {
			this.failAll(new Error("Kernel bridge closed"));
			return;
		}
		this.failAll(new Error("Kernel bridge closed"));
		try {
			child.stdin.write(`${JSON.stringify({ type: "shutdown", id: randomUUID() })}\n`);
		} catch {
			// Ignore shutdown write failures.
		}
		await this.terminateChild(child, this.options.shutdownGraceMs ?? 300, this.options.shutdownKillMs ?? 1500);
	}
}

/**
 * Python snippets injected into the REPL namespace for inspect operations.
 * All snippets avoid mutating user variables and keep `_ih` untouched by using
 * exec() on a clean dict with a reserved helper name.
 */
const BOUNDED_PREVIEW_PY = `
    import itertools, math, reprlib
    _pa_repr = reprlib.Repr()
    _pa_repr.maxlevel = 2
    _pa_repr.maxtuple = 4
    _pa_repr.maxlist = 4
    _pa_repr.maxarray = 4
    _pa_repr.maxdict = 4
    _pa_repr.maxset = 4
    _pa_repr.maxfrozenset = 4
    _pa_repr.maxdeque = 4
    _pa_repr.maxstring = 120
    _pa_repr.maxlong = 40
    _pa_repr.maxother = 120
    def _clamp_text(s, limit):
        return s[:limit] + "..." if len(s) > limit else s
    def _preview(v, limit=400, depth=0):
        try:
            if isinstance(v, str):
                n = len(v)
                if n > limit:
                    s = repr(v[:limit])
                    if len(s) > limit:
                        s = s[:limit]
                    return f"{s}... ({n} chars)"
                return _clamp_text(repr(v), limit)
            if isinstance(v, (bytes, bytearray, memoryview)):
                n = len(v)
                head = bytes(v[:64])
                s = repr(head)
                if n > 64:
                    s = f"{s}... ({n} bytes)"
                return _clamp_text(s, limit)
            if v is None or isinstance(v, (bool, float)):
                return repr(v)
            if isinstance(v, int):
                if v.bit_length() > 1000:
                    return f"<int ~{v.bit_length()} bits>"
                return repr(v)
            if isinstance(v, (list, tuple)):
                n = len(v)
                if depth >= 2:
                    return f"<{type(v).__name__} len={n}>"
                max_items = 5 if depth == 0 else 3
                item_lim = 80 if depth == 0 else 40
                tail = f"... ({n} items)"
                reserve = len(tail) + 6
                parts = []
                used = 2
                for x in v[:max_items]:
                    p = _preview(x, item_lim, depth + 1)
                    if parts and used + len(p) + 2 + reserve > limit:
                        break
                    parts.append(p)
                    used += len(p) + 2
                if n > len(parts):
                    parts.append(tail)
                if isinstance(v, list):
                    s = "[" + ", ".join(parts) + "]"
                else:
                    s = "(" + ", ".join(parts) + ("," if n == 1 else "") + ")"
                return _clamp_text(s, limit)
            if isinstance(v, (set, frozenset)):
                n = len(v)
                if depth >= 2:
                    return f"<{type(v).__name__} len={n}>"
                max_items = 5 if depth == 0 else 3
                item_lim = 80 if depth == 0 else 40
                tail = f"... ({n} items)"
                reserve = len(tail) + 16
                parts = []
                used = 2
                for x in itertools.islice(v, max_items):
                    p = _preview(x, item_lim, depth + 1)
                    if parts and used + len(p) + 2 + reserve > limit:
                        break
                    parts.append(p)
                    used += len(p) + 2
                if n > len(parts):
                    parts.append(tail)
                if n == 0:
                    s = f"{type(v).__name__}()"
                elif isinstance(v, set):
                    s = "{" + ", ".join(parts) + "}"
                else:
                    s = "frozenset({" + ", ".join(parts) + "})"
                return _clamp_text(s, limit)
            if isinstance(v, dict):
                n = len(v)
                if depth >= 2:
                    return f"<dict len={n}>"
                max_items = 5 if depth == 0 else 3
                item_lim = 60 if depth == 0 else 30
                tail = f"... ({n} keys)"
                reserve = len(tail) + 6
                parts = []
                used = 2
                for k, val in itertools.islice(v.items(), max_items):
                    p = f"{_preview(k, 40, depth + 1)}: {_preview(val, item_lim, depth + 1)}"
                    if parts and used + len(p) + 2 + reserve > limit:
                        break
                    parts.append(p)
                    used += len(p) + 2
                if n > len(parts):
                    parts.append(tail)
                return _clamp_text("{" + ", ".join(parts) + "}", limit)
            mod = getattr(type(v), "__module__", "") or ""
            typ = type(v).__name__
            if "PIL" in mod and "Image" in typ:
                return _clamp_text(f"<{typ} size={getattr(v, 'size', None)} mode={getattr(v, 'mode', None)}>", limit)
            if "matplotlib" in mod and "Figure" in typ:
                return _clamp_text(f"<{typ}>", limit)
            if (typ == "DataFrame" and ("pandas" in mod or hasattr(v, "iloc"))) or (
                hasattr(v, "columns") and hasattr(v, "iloc") and hasattr(v, "shape")
            ):
                sh = getattr(v, "shape", None)
                cols_obj = getattr(v, "columns", None)
                col_names = []
                total_cols = None
                if cols_obj is not None:
                    try:
                        total_cols = len(cols_obj)
                        col_names = [str(c)[:40] for c in list(cols_obj[:6])]
                    except Exception:
                        pass
                extra = f", ... +{total_cols - len(col_names)} cols" if total_cols and total_cols > len(col_names) else ""
                return _clamp_text(f"DataFrame(shape={sh}, columns={col_names}{extra})", limit)
            if "pandas" in mod or "pyarrow" in mod:
                sh = getattr(v, "shape", None)
                dt = getattr(v, "dtype", None) or getattr(v, "type", None)
                n = None
                try:
                    n = len(v)
                except Exception:
                    pass
                head_parts = []
                try:
                    if hasattr(v, "iloc"):
                        head_slice = list(v.iloc[:4])
                    elif n is not None:
                        head_slice = list(v[:4])
                    else:
                        head_slice = []
                    head_parts = [_preview(x, 50, depth + 1) for x in head_slice]
                except Exception:
                    pass
                info = [f"len={n}" if n is not None else f"shape={sh}"]
                if dt is not None:
                    info.append(f"dtype={dt}")
                if head_parts:
                    suffix = ", ..." if n is not None and n > len(head_parts) else ""
                    info.append("head=[" + ", ".join(head_parts) + suffix + "]")
                return _clamp_text(f"{typ}(" + ", ".join(info) + ")", limit)
            sh = getattr(v, "shape", None)
            dt = getattr(v, "dtype", None)
            if sh is not None and dt is not None:
                try:
                    sh_t = tuple(int(x) for x in sh)
                except Exception:
                    sh_t = sh
                return _clamp_text(f"{typ}(shape={sh_t}, dtype={dt})", limit)
            if not isinstance(v, type) and hasattr(v, "__len__"):
                try:
                    n = len(v)
                    if n > 100:
                        tname = f"{mod}.{typ}" if mod and mod != "builtins" else typ
                        return _clamp_text(f"<{tname} len={n}>", limit)
                except Exception:
                    pass
            return _clamp_text(_pa_repr.repr(v), limit)
        except Exception as e:
            return _clamp_text(f"<repr error: {e}>", limit)
    def _bounded_json_value(v, max_depth=4, max_items=200, max_str=4096, budget=None, depth=0):
        if budget is None:
            budget = [65536]
        if budget[0] <= 0:
            return "... [truncated]"
        if v is None or isinstance(v, bool):
            budget[0] -= 8
            return v
        if isinstance(v, int):
            if v.bit_length() > 1000:
                s = f"<int ~{v.bit_length()} bits>"
                budget[0] -= len(s)
                return s
            budget[0] -= 16
            return v
        if isinstance(v, float):
            if math.isnan(v) or math.isinf(v):
                s = str(v)
                budget[0] -= len(s)
                return s
            budget[0] -= 16
            return v
        if isinstance(v, str):
            s = v[:max_str] + f"... ({len(v)} chars)" if len(v) > max_str else v
            if len(s) > budget[0]:
                take = max(64, budget[0])
                s = s[:take] + "... [truncated]"
            budget[0] -= len(s)
            return s
        if isinstance(v, (list, tuple)):
            if depth >= max_depth:
                s = _preview(v, 200)
                budget[0] -= len(s)
                return s
            n = len(v)
            limit_n = min(n, max_items)
            out = []
            for item in itertools.islice(v, limit_n):
                if budget[0] <= 0:
                    out.append(f"... [{n - len(out)} more items truncated]")
                    break
                out.append(_bounded_json_value(item, max_depth, max_items, max_str, budget, depth + 1))
            if n > limit_n and budget[0] > 0:
                out.append(f"... [{n - limit_n} more items]")
                budget[0] -= 32
            return out
        if isinstance(v, dict):
            if depth >= max_depth:
                s = _preview(v, 200)
                budget[0] -= len(s)
                return s
            n = len(v)
            limit_n = min(n, max_items)
            out = {}
            taken = 0
            for k, val in itertools.islice(v.items(), limit_n):
                if budget[0] <= 0:
                    out["..."] = f"[{n - taken} more keys truncated]"
                    break
                ks = k if isinstance(k, str) else _preview(k, 120)
                if len(ks) > 200:
                    ks = ks[:200] + "..."
                budget[0] -= len(ks) + 4
                out[ks] = _bounded_json_value(val, max_depth, max_items, max_str, budget, depth + 1)
                taken += 1
            if n > limit_n and budget[0] > 0:
                out["..."] = f"[{n - limit_n} more keys]"
                budget[0] -= 32
            return out
        s = _preview(v, 400)
        budget[0] -= len(s)
        return s
`;

const INSPECT_HELPERS_PY = `
    import base64, io, json
${BOUNDED_PREVIEW_PY}
    def _shape(v):
        s = getattr(v, "shape", None)
        if s is not None:
            try: return "x".join(str(x) for x in s)
            except Exception: return None
        if isinstance(v, (list, tuple, dict, set)):
            try: return f"len={len(v)}"
            except Exception: return None
        return None
    def _var_kind(v, mod, typ):
        if isinstance(v, (bytes, bytearray)) and (list(v[:4]) == [137, 80, 78, 71] or list(v[:3]) == [255, 216, 255]):
            return "image"
        if "PIL" in mod and "Image" in typ:
            return "image"
        if "matplotlib" in mod and "Figure" in typ:
            return "image"
        if (typ == "DataFrame" and ("pandas" in mod or hasattr(v, "iloc"))) or (hasattr(v, "columns") and hasattr(v, "to_dict") and hasattr(v, "itertuples")):
            return "dataframe"
        if isinstance(v, (int, float, bool, str, type(None))):
            return "scalar"
        return "other"
`;

/**
 * Shared transport wrapper for GUI inspect Python snippets.
 *
 * Daemon `execute_python` caps `stdout` at 65,536 characters (see DEFAULT_MAX_OUTPUT_CHARS in
 * repl-manager.ts). A large namespace (200+ variables, rich previews or image/HTML payloads)
 * therefore loses its closing `__PA_JSON_END__` marker and surfaces as `python_error`.
 *
 * Transport order:
 * 1. `rlm.emit` / `repl.emit` with a custom display MIME (`application/vnd.prime-agent.inspect+json`):
 *    the host kernel client collects attachments on a separate array from stdout, with a 10 MB
 *    per-attachment cap and 16 MB protocol frame cap. Small payloads ride one attachment.
 * 2. Oversized payloads (>3 MB base64) are zlib+base64 compressed into 512 KB chunks and emitted via
 *    individual display events, so every protocol frame stays small and well below frame limits.
 * 3. Fallback when `emit` is unavailable: write base64 chunks to stdout as small individual lines
 *    (<16 KB each) with end markers per chunk, avoiding a single oversized stdout line and allowing
 *    partial reassembly as long as the 64 KiB stdout budget holds.
 */
export const INSPECT_TRANSPORT_MIME = "application/vnd.prime-agent.inspect+json";

const INSPECT_TRANSPORT_PY = `
def __pa_emit_payload__(__pa_text__):
    import base64 as __pa_b64, zlib as __pa_zlib
    __pa_raw__ = __pa_text__.encode("utf-8")
    __pa_b64s__ = __pa_b64.b64encode(__pa_raw__).decode("ascii")
    try:
        try:
            from rlm import emit as __pa_emit__
        except Exception:
            from rlm.repl import emit as __pa_emit__
    except Exception:
        __pa_emit__ = None
    if __pa_emit__ is not None:
        try:
            __pa_outer__ = "application/vnd.prime-agent.attachment+json"
            if len(__pa_b64s__) <= 3000000:
                __pa_emit__({__pa_outer__: {
                    "mime_type": "application/vnd.prime-agent.inspect+json",
                    "data": __pa_b64s__,
                }})
                return
            __pa_comp__ = __pa_b64.b64encode(__pa_zlib.compress(__pa_raw__, 6)).decode("ascii")
            if len(__pa_comp__) <= 3000000:
                __pa_emit__({__pa_outer__: {
                    "mime_type": "application/vnd.prime-agent.inspect+json",
                    "data": __pa_comp__,
                    "path": "__pa_compressed_zlib_b64__",
                }})
                return
            __pa_chunk_size__ = 512 * 1024
            __pa_total__ = (len(__pa_comp__) + __pa_chunk_size__ - 1) // __pa_chunk_size__
            for __pa_idx__ in range(__pa_total__):
                __pa_emit__({__pa_outer__: {
                    "mime_type": "application/vnd.prime-agent.inspect+json",
                    "data": __pa_comp__[__pa_idx__ * __pa_chunk_size__:(__pa_idx__ + 1) * __pa_chunk_size__],
                    "path": f"__pa_chunk__:{__pa_idx__}:{__pa_total__}",
                }})
            return
        except Exception:
            pass
    __pa_step__ = 12 * 1024
    __pa_parts__ = [__pa_b64s__[__pa_i__:__pa_i__ + __pa_step__] for __pa_i__ in range(0, len(__pa_b64s__), __pa_step__)]
    print("__PA_B64_BEGIN__" + str(len(__pa_parts__)))
    for __pa_p__ in __pa_parts__:
        print("__PA_B64_PART__" + __pa_p__)
    print("__PA_B64_END__")
`;

export function buildInspectListCode(): string {
	return `def __pa_gui_run__():
${INSPECT_HELPERS_PY}
    _out = []
    _ns = dict(globals())
    for _k in sorted(_ns):
        if _k.startswith("_") or _k.startswith("__pa_") or _k in ("In", "Out", "get_ipython", "exit", "quit", "open", "rlm", "mcp", "bash", "asyncio"):
            continue
        _v = _ns[_k]
        _mod = getattr(type(_v), "__module__", "") or ""
        _typ = type(_v).__name__
        _type_str = f"{_mod}.{_typ}" if _mod and _mod != "builtins" else _typ
        _size = None
        try:
            if isinstance(_v, (list, tuple, dict, set, str, bytes, bytearray)):
                _size = len(_v)
            else:
                _sh = getattr(_v, "shape", None)
                if _sh is not None and len(_sh) > 0:
                    _sz = 1
                    for _d in _sh:
                        _sz *= int(_d)
                    _size = _sz
        except Exception:
            _size = None
        _out.append({"name": _k, "type": _type_str, "typeName": _type_str, "reprPreview": _preview(_v), "shape": _shape(_v), "size": _size, "kind": _var_kind(_v, _mod, _typ)})
    return json.dumps(_out, ensure_ascii=False)
${INSPECT_TRANSPORT_PY}
try:
    __pa_emit_payload__(__pa_gui_run__())
finally:
    globals().pop("__pa_gui_run__", None)
`;
}

export function buildInspectDetailCode(targetExpr: string): string {
	const exprLiteral = JSON.stringify(targetExpr);
	return `def __pa_gui_run__():
${INSPECT_HELPERS_PY}
    _ns = dict(globals())
    _expr = ${exprLiteral}
    try:
        _v = eval(_expr, _ns)
    except Exception as _e:
        return json.dumps({"error": f"{type(_e).__name__}: {_e}"}, ensure_ascii=False)
    _mod = getattr(type(_v), "__module__", "") or ""
    _typ = type(_v).__name__
    _vkind = _var_kind(_v, _mod, _typ)
    _res = {"name": _expr, "type": f"{_mod}.{_typ}" if _mod and _mod != "builtins" else _typ, "reprPreview": _preview(_v), "shape": _shape(_v), "kind": _vkind}
    if _vkind == "image":
        try:
            if "matplotlib" in _mod and "Figure" in _typ:
                _buf = io.BytesIO()
                _v.savefig(_buf, format="png")
                _buf.seek(0)
                _res["image"] = {"mimeType": "image/png", "dataBase64": base64.b64encode(_buf.read()).decode("ascii")}
            elif hasattr(_v, "save"):
                _buf = io.BytesIO()
                _v.save(_buf, format="PNG")
                _buf.seek(0)
                _res["image"] = {"mimeType": "image/png", "dataBase64": base64.b64encode(_buf.read()).decode("ascii")}
        except Exception as _e:
            _res["imageError"] = str(_e)
    elif _vkind == "dataframe":
        try:
            _total_rows = int(_v.shape[0])
            _total_cols = int(_v.shape[1])
            _max_rows = min(_total_rows, 50)
            _max_cols = min(_total_cols, 30)
            _head = _v.iloc[:_max_rows, :_max_cols]
            _cols = [str(c) for c in _head.columns]
            _rows = []
            for _r in _head.itertuples(index=False, name=None):
                _row = []
                for _c in _r:
                    try:
                        if isinstance(_c, str) and len(_c) > 500:
                            _row.append(_c[:500] + "...")
                        elif _c is None or isinstance(_c, (bool, int, str)):
                            _row.append(_c)
                        elif isinstance(_c, float) and not (math.isnan(_c) or math.isinf(_c)):
                            _row.append(_c)
                        else:
                            _row.append(_preview(_c, 200))
                    except Exception:
                        _row.append("<unprintable>")
                _rows.append(_row)
            _res["dataframe"] = {"columns": _cols, "rows": _rows, "rowCount": len(_rows), "colCount": len(_cols), "totalRows": _total_rows, "totalCols": _total_cols, "truncated": _total_rows > _max_rows or _total_cols > _max_cols}
        except Exception as _e:
            _res["dataframeError"] = str(_e)
    else:
        try:
            if _v is None or isinstance(_v, (bool, int, float, str, list, tuple, dict)):
                _bval = _bounded_json_value(_v)
                if len(json.dumps(_bval, ensure_ascii=False)) <= 131072:
                    _res["value"] = _bval
                else:
                    _res["value"] = _preview(_v, 2000)
            else:
                _res["value"] = _preview(_v)
        except Exception:
            _res["value"] = _preview(_v)
    return json.dumps(_res, ensure_ascii=False)
${INSPECT_TRANSPORT_PY}
try:
    __pa_emit_payload__(__pa_gui_run__())
finally:
    globals().pop("__pa_gui_run__", None)
`;
}

const INSPECT_DETAIL_HELPERS_PY = `
    import base64, io, json
${BOUNDED_PREVIEW_PY}
    def _size_label(v, kind):
        try:
            if kind == "dataframe":
                sh = getattr(v, "shape", None)
                if sh is not None and len(sh) >= 2:
                    return f"{int(sh[0])} x {int(sh[1])}"
            if kind == "image":
                sz = getattr(v, "size", None)
                if isinstance(sz, tuple) and len(sz) >= 2 and isinstance(sz[0], int):
                    return f"{sz[0]}x{sz[1]} px"
                bbox = v.getbbox() if hasattr(v, "getbbox") else None
                if bbox:
                    return f"{bbox[2]-bbox[0]}x{bbox[3]-bbox[1]} px"
            sh = getattr(v, "shape", None)
            if sh is not None:
                return "x".join(str(x) for x in sh)
            if isinstance(v, (list, tuple, dict, set)):
                return f"{len(v)} items"
            if isinstance(v, (bytes, bytearray, memoryview)):
                n = len(v)
                return f"{n} B" if n < 1024 else (f"{n/1024:.1f} KB" if n < 1048576 else f"{n/1048576:.1f} MB")
            if isinstance(v, str):
                return f"{len(v)} chars"
            s = _preview(v, 400)
            return f"{len(s)} chars"
        except Exception:
            return ""

    def _detail_repr(v, max_chars=20000):
        try:
            if isinstance(v, str):
                if len(v) > max_chars:
                    s = repr(v[:max_chars])
                    if len(s) > max_chars:
                        s = s[:max_chars]
                    return s + f"\\n... [truncated, {len(v)} chars total]"
                s = repr(v)
                return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
            if isinstance(v, (bytes, bytearray, memoryview)):
                n = len(v)
                if n > 4096:
                    s = repr(bytes(v[:4096]))
                    if len(s) > max_chars:
                        s = s[:max_chars]
                    return s + f"\\n... [truncated, {n} bytes total]"
                s = repr(bytes(v))
                return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
            if isinstance(v, (list, tuple)):
                n = len(v)
                parts = []
                used = 2
                for item in itertools.islice(v, 200):
                    p = _preview(item, 400)
                    parts.append(p)
                    used += len(p) + 2
                    if used >= max_chars:
                        break
                if n > len(parts):
                    parts.append(f"... ({n - len(parts)} more items)")
                if isinstance(v, list):
                    s = "[" + ", ".join(parts) + "]"
                else:
                    s = "(" + ", ".join(parts) + ("," if n == 1 else "") + ")"
                return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
            if isinstance(v, (set, frozenset)):
                n = len(v)
                parts = []
                used = 2
                for item in itertools.islice(v, 200):
                    p = _preview(item, 400)
                    parts.append(p)
                    used += len(p) + 2
                    if used >= max_chars:
                        break
                if n > len(parts):
                    parts.append(f"... ({n - len(parts)} more items)")
                if n == 0:
                    s = f"{type(v).__name__}()"
                elif isinstance(v, set):
                    s = "{" + ", ".join(parts) + "}"
                else:
                    s = "frozenset({" + ", ".join(parts) + "})"
                return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
            if isinstance(v, dict):
                n = len(v)
                parts = []
                used = 2
                for k, val in itertools.islice(v.items(), 200):
                    p = f"{_preview(k, 120)}: {_preview(val, 400)}"
                    parts.append(p)
                    used += len(p) + 2
                    if used >= max_chars:
                        break
                if n > len(parts):
                    parts.append(f"... ({n - len(parts)} more keys)")
                s = "{" + ", ".join(parts) + "}"
                return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
            mod = getattr(type(v), "__module__", "") or ""
            typ = type(v).__name__
            if (typ == "DataFrame" and ("pandas" in mod or hasattr(v, "iloc"))) or (
                hasattr(v, "columns") and hasattr(v, "iloc") and hasattr(v, "shape")
            ):
                head = v.iloc[:50, :30] if hasattr(v, "iloc") else v.head(50)
                s = repr(head)
                return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
            if "pandas" in mod or "pyarrow" in mod:
                if hasattr(v, "iloc"):
                    s = repr(v.iloc[:50])
                    return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
                return _preview(v, min(max_chars, 2000))
            sh = getattr(v, "shape", None)
            dt = getattr(v, "dtype", None)
            if sh is not None and dt is not None:
                return _preview(v, min(max_chars, 2000))
            if not isinstance(v, type) and hasattr(v, "__len__"):
                try:
                    if len(v) > 200:
                        return _preview(v, min(max_chars, 2000))
                except Exception:
                    pass
            s = repr(v)
            return s[:max_chars] + "\\n... [truncated]" if len(s) > max_chars else s
        except Exception as e:
            return f"<repr error: {e}>"

    def _is_df(v):
        try:
            import pandas as _pd
            if isinstance(v, _pd.DataFrame):
                return True
        except Exception:
            pass
        return hasattr(v, "columns") and hasattr(v, "to_dict") and hasattr(v, "itertuples")

    def _df_info(v):
        sh = getattr(v, "shape", None)
        if sh is not None:
            try:
                if len(sh) >= 2:
                    return int(sh[0]), int(sh[1])
            except Exception:
                pass
        try:
            return len(v), len(list(v.columns))
        except Exception:
            return 0, len(list(getattr(v, "columns", [])))

    def _png_b64_from_obj(v, mod, typ):
        if isinstance(v, (bytes, bytearray, memoryview)):
            raw = bytes(v)
            if raw.startswith(b"\\x89PNG\\r\\n\\x1a\\n"):
                return "image/png", base64.b64encode(raw).decode("ascii")
            if raw.startswith(b"\\xff\\xd8\\xff"):
                return "image/jpeg", base64.b64encode(raw).decode("ascii")
            return None, None
        if "matplotlib" in mod or ("Figure" in typ and hasattr(v, "savefig")):
            buf = io.BytesIO()
            v.savefig(buf, format="png")
            return "image/png", base64.b64encode(buf.getvalue()).decode("ascii")
        if "PIL" in mod or (hasattr(v, "save") and hasattr(v, "mode")):
            buf = io.BytesIO()
            fmt = "JPEG" if (getattr(v, "format", None) in ("JPEG", "JPG")) else "PNG"
            v.save(buf, format=fmt)
            mime = "image/jpeg" if fmt == "JPEG" else "image/png"
            return mime, base64.b64encode(buf.getvalue()).decode("ascii")
        return None, None

    def _is_image(v, mod, typ):
        if isinstance(v, (bytes, bytearray, memoryview)):
            raw = bytes(v)
            return raw.startswith(b"\\x89PNG\\r\\n\\x1a\\n") or raw.startswith(b"\\xff\\xd8\\xff")
        if "PIL" in mod and "Image" in typ:
            return True
        if "matplotlib" in mod and "Figure" in typ:
            return True
        if hasattr(v, "save") and (hasattr(v, "mode") or hasattr(v, "savefig")):
            return True
        return False

    def _to_str_cell(c):
        try:
            if c is None:
                return ""
            if isinstance(c, str):
                return c[:500] + "..." if len(c) > 500 else c
            if isinstance(c, (int, float, bool)):
                return str(c)
            s = _preview(c, 500)
            return s if s else ""
        except Exception:
            return "<unprintable>"

    def _inspect_var(name, v):
        mod = getattr(type(v), "__module__", "") or ""
        typ = type(v).__name__
        type_name = f"{mod}.{typ}" if mod and mod != "builtins" else typ
        full_repr = _detail_repr(v, 20000)
        is_img = _is_image(v, mod, typ)
        is_df = (not is_img) and _is_df(v)
        shape = None
        sh = getattr(v, "shape", None)
        if sh is not None:
            try:
                shape = "x".join(str(x) for x in sh)
            except Exception:
                shape = None
        elif isinstance(v, (list, tuple, dict, set)):
            shape = f"len={len(v)}"
        res = {
            "name": name,
            "type": type_name,
            "typeName": type_name,
            "repr": full_repr,
            "reprPreview": full_repr[:400],
            "isImage": is_img,
            "isDataFrame": is_df,
            "isDataframe": is_df,
            "sizeLabel": _size_label(v, "dataframe" if is_df else ("image" if is_img else "other")),
            "kind": "image" if is_img else ("dataframe" if is_df else "other"),
        }
        if shape is not None:
            res["shape"] = shape
        if isinstance(v, (list, tuple, dict, set)):
            res["size"] = len(v)
        elif is_df:
            nr, nc = _df_info(v)
            res["size"] = nr * nc
            res["rowCount"] = nr
            res["colCount"] = nc
        elif sh is not None:
            try:
                import math as _math
                res["size"] = int(_math.prod(int(x) for x in sh))
            except Exception:
                pass
        if is_img:
            mime, b64 = _png_b64_from_obj(v, mod, typ)
            if mime and b64:
                res["image"] = {"mimeType": mime, "dataBase64": b64}
                if isinstance(v, (bytes, bytearray, memoryview)):
                    try:
                        from PIL import Image as _PILImage
                        im = _PILImage.open(io.BytesIO(bytes(v)))
                        res["image"]["mimeType"] = "image/png"
                        buf = io.BytesIO()
                        im.save(buf, format="PNG")
                        res["image"]["dataBase64"] = base64.b64encode(buf.getvalue()).decode("ascii")
                    except Exception:
                        pass
        elif is_df:
            try:
                nr, nc = _df_info(v)
                max_rows = min(nr, 50)
                max_cols = min(nc, 30)
                head = v.iloc[:max_rows, :max_cols] if hasattr(v, "iloc") else v.head(max_rows)
                cols = [str(c) for c in list(head.columns)[:max_cols]]
                rows = []
                for r in head.itertuples(index=False, name=None):
                    rows.append([_to_str_cell(c) for c in list(r)[:max_cols]])
                res["table"] = {"columns": cols, "rows": rows, "totalRows": nr, "totalCols": nc, "rowCount": len(rows), "colCount": len(cols), "truncated": nr > max_rows or nc > max_cols}
                # Also keep legacy dataframe alias for older callers
                res["dataframe"] = res["table"]
                html_str = v.to_html(max_rows=50, max_cols=30) if hasattr(v, "to_html") else None
                if html_str:
                    res["html"] = html_str[:50000]
            except Exception as e:
                res["tableError"] = str(e)
        else:
            try:
                if v is None or isinstance(v, (bool, int, float, str, list, tuple, dict)):
                    _bval = _bounded_json_value(v)
                    if len(json.dumps(_bval, ensure_ascii=False)) <= 131072:
                        res["value"] = _bval
                    else:
                        res["value"] = full_repr[:2000]
                else:
                    res["value"] = full_repr[:2000]
            except Exception:
                res["value"] = full_repr[:2000]
            if hasattr(v, "_repr_html_"):
                try:
                    h = v._repr_html_()
                    if isinstance(h, str) and h:
                        res["html"] = h[:50000]
                except Exception:
                    pass
        return res
`;

export function buildInspectPagedListCode(start: number, end: number): string {
	return `import json as __pa_j
def __pa_pg__():
${BOUNDED_PREVIEW_PY}
    _ns = dict(globals())
    _keys = [k for k in sorted(_ns) if not k.startswith("_") and k not in ("In","Out","get_ipython","exit","quit","open","rlm","mcp","bash","asyncio")]
    _items = []
    for _k in _keys[${start}:${end}]:
        _v = _ns[_k]
        _mod = getattr(type(_v), "__module__", "") or ""
        _typ = type(_v).__name__
        _r = _preview(_v, 200)
        _items.append({"name": _k, "type": f"{_mod}.{_typ}" if _mod and _mod != "builtins" else _typ, "reprPreview": _r})
    return __pa_j.dumps({"total": len(_keys), "variables": _items}, ensure_ascii=False)
print("__PA_JSON_BEGIN__" + __pa_pg__() + "__PA_JSON_END__")`;
}

export function buildInspectVarDetailCode(name: string): string {
	const nameLiteral = JSON.stringify(name);
	return `def __pa_gui_detail__():
${INSPECT_DETAIL_HELPERS_PY}
    _ns = dict(globals())
    _target = ${nameLiteral}
    if _target in _ns:
        _v = _ns[_target]
    else:
        try:
            _v = eval(_target, _ns)
        except Exception as _e:
            return json.dumps({"error": f"{type(_e).__name__}: {_e}", "name": _target}, ensure_ascii=False)
    return json.dumps(_inspect_var(_target, _v), ensure_ascii=False)
${INSPECT_TRANSPORT_PY}
try:
    __pa_emit_payload__(__pa_gui_detail__())
finally:
    globals().pop("__pa_gui_detail__", None)
`;
}
