import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join as joinPath, resolve as resolvePath } from "node:path";
import { fileURLToPath } from "node:url";
import { ensureKernelPython, kernelVenvPython } from "../../coding-agent/src/core/kernel/bootstrap.js";
import type { OutputImage } from "./protocol.js";
import { isRecord } from "./protocol.js";

interface KernelFrame {
	event: string;
	id?: string | null;
	[ key: string ]: unknown;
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
export class DirectReplKernel {
	private child: ChildProcessWithoutNullStreams | undefined;
	private buffer = "";
	private readyPromise: Promise<void> | undefined;
	private readyResolve: (() => void) | undefined;
	private readyReject: ((error: Error) => void) | undefined;
	private readonly pending = new Map<string, PendingCell>();
	private startPromise: Promise<void> | undefined;
	private closed = false;
	private tail: Promise<unknown> = Promise.resolve();

	constructor(
		private readonly options: {
			pythonPath?: string;
			cwd?: string;
			pythonPathEnv?: string;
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
		const requestedCwd = this.options.cwd && existsSync(this.options.cwd) ? this.options.cwd : process.cwd();
		const child = spawn(python, ["-m", "rlm.repl"], {
			cwd: requestedCwd,
			env: {
				...process.env,
				...(extraPaths.length > 0 ? { PYTHONPATH: extraPaths.join(process.platform === "win32" ? ";" : ":") } : {}),
				PYTHONUTF8: "1",
				PYTHONIOENCODING: "utf-8",
				PRIME_AGENT_KERNEL_OWNER_PID: String(process.pid),
			},
			stdio: ["pipe", "pipe", "pipe"],
		});
		this.child = child;
		this.closed = false;
		this.readyPromise = new Promise<void>((res, rej) => {
			this.readyResolve = res;
			this.readyReject = rej;
		});

		child.stdout.on("data", (chunk: Buffer) => this.onData(chunk));
		child.stderr.on("data", (chunk: Buffer) => {
			const text = chunk.toString("utf8");
			for (const cell of this.pending.values()) cell.stderr.push(text);
		});
		child.on("error", (error) => this.failAll(error));
		child.on("exit", (code, signal) => {
			this.failAll(new Error(`Python kernel exited (code=${String(code)}, signal=${String(signal)})`));
		});

		const timer = setTimeout(() => {
			this.readyReject?.(new Error("Timed out waiting for rlm.repl ready event"));
		}, 30_000);
		try {
			await this.readyPromise;
		} finally {
			clearTimeout(timer);
		}
	}

	private async resolvePython(): Promise<{ python: string }> {
		if (this.options.pythonPath) return { python: this.options.pythonPath };
		if (process.env.PA_PYTHON_PATH) return { python: process.env.PA_PYTHON_PATH };
		// Use the official kernel bootstrap so pyvenv.cfg, runtime version, and dependencies match Prime Agent.
		const python = await ensureKernelPython();
		return { python };
	}

	private findRuntimeSrc(): string | undefined {
		const here = dirname(fileURLToPath(import.meta.url));
		const candidates = [
			resolvePath(here, "../../../prime-agent-runtime/src"),
			resolvePath(here, "../../../../prime-agent-runtime/src"),
		];
		for (const c of candidates) {
			if (existsSync(joinPath(c, "rlm", "repl.py"))) return c;
		}
		return undefined;
	}

	private onData(chunk: Buffer): void {
		this.buffer += chunk.toString("utf8");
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
			for (const fn of [...this.restoreListeners]) fn(frame);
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
				const tb = Array.isArray(frame.traceback) ? frame.traceback.filter((x): x is string => typeof x === "string").join("\n") : "";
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
		this.readyReject?.(error);
		for (const cell of this.pending.values()) cell.reject(error);
		this.pending.clear();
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
			child.stdin.write(`${JSON.stringify({ type: "execute", id, code })}\n`, "utf8", (err) => {
				if (err) {
					clearTimeout(timer);
					this.pending.delete(id);
					reject(err);
				}
			});
		});
	}

	restore(path: string, timeoutMs = 30_000): Promise<{ restored: string[] }> {
		const run = async () => {
			await this.start();
			const child = this.child;
			if (!child) throw new Error("Python kernel is not running");
			const id = randomUUID();
			return new Promise<{ restored: string[] }>((resolve, reject) => {
				const timer = setTimeout(() => reject(new Error("Restore timed out")), timeoutMs);
				const handler = (frame: KernelFrame) => {
					if (frame.event !== "done" || String(frame.id) !== id) return;
					clearTimeout(timer);
					this.restoreListeners = this.restoreListeners.filter((fn) => fn !== handler);
					resolve({ restored: Array.isArray(frame.restored) ? frame.restored.filter((x): x is string => typeof x === "string") : [] });
				};
				this.restoreListeners.push(handler);
				child.stdin.write(`${JSON.stringify({ type: "restore", id, path })}\n`);
			});
		};
		const next = this.tail.then(run, run);
		this.tail = next.catch(() => undefined);
		return next;
	}

	private restoreListeners: ((frame: KernelFrame) => void)[] = [];

	async shutdown(): Promise<void> {
		this.closed = true;
		const child = this.child;
		this.child = undefined;
		if (!child) return;
		this.failAll(new Error("Kernel bridge closed"));
		try {
			child.stdin.write(`${JSON.stringify({ type: "shutdown", id: randomUUID() })}\n`);
		} catch {
			// Ignore shutdown write failures.
		}
		child.kill();
	}
}

/**
 * Python snippets injected into the REPL namespace for inspect operations.
 * All snippets avoid mutating user variables and keep `_ih` untouched by using
 * exec() on a clean dict with a reserved helper name.
 */
const INSPECT_HELPERS_PY = `
    import base64, io, json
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
        if "PIL" in mod and "Image" in typ:
            return "image"
        if "matplotlib" in mod and "Figure" in typ:
            return "image"
        if typ == "DataFrame" and ("pandas" in mod or hasattr(v, "iloc")):
            return "dataframe"
        if isinstance(v, (int, float, bool, str, type(None))):
            return "scalar"
        return "other"
    def _preview(v):
        try:
            s = repr(v)
        except Exception as e:
            s = f"<repr error: {e}>"
        if len(s) > 400:
            s = s[:400] + "..."
        return s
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
        _out.append({"name": _k, "type": f"{_mod}.{_typ}" if _mod and _mod != "builtins" else _typ, "reprPreview": _preview(_v), "shape": _shape(_v), "kind": _var_kind(_v, _mod, _typ)})
    return json.dumps(_out, ensure_ascii=False)
try:
    print("__PA_JSON_BEGIN__" + __pa_gui_run__() + "__PA_JSON_END__")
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
                        json.dumps(_c)
                        _row.append(_c)
                    except Exception:
                        _row.append(str(_c))
                _rows.append(_row)
            _res["dataframe"] = {"columns": _cols, "rows": _rows, "rowCount": len(_rows), "colCount": len(_cols), "totalRows": _total_rows, "totalCols": _total_cols, "truncated": _total_rows > _max_rows or _total_cols > _max_cols}
        except Exception as _e:
            _res["dataframeError"] = str(_e)
    else:
        try:
            json.dumps(_v)
            _res["value"] = _v
        except Exception:
            _res["value"] = _preview(_v)
    return json.dumps(_res, ensure_ascii=False)
try:
    print("__PA_JSON_BEGIN__" + __pa_gui_run__() + "__PA_JSON_END__")
finally:
    globals().pop("__pa_gui_run__", None)
`;
}
