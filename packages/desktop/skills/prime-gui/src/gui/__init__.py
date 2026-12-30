r"""Prime Agent Desktop GUI control module (``import gui`` or ``import prime_gui``).

Talk directly to the desktop bridge (``prime-agent-gui-host``) over its NDJSON
Named Pipe (Windows) or Unix domain socket (macOS / Linux). Commands sent here
are executed by the desktop ``PrimeAgentApp`` command dispatcher, sharing the
same reducer and ``layout_history`` undo stack as mouse clicks and shortcuts.

Endpoint discovery order (first match wins):
1. ``pipe=...`` passed to ``gui.connect()`` or any command.
2. Platform-specific alias: ``PA_BRIDGE_SOCKET`` (POSIX) or ``PA_BRIDGE_PIPE`` (Windows).
3. Canonical variable ``PA_GUI_PIPE``.
4. File named by ``PA_GUI_PIPE_FILE`` (written atomically by ``gui-host`` on startup).
5. Platform default: ``\\.\pipe\prime-agent-gui-desktop`` on Windows, or
   ``<PA_DESKTOP_RUNTIME_DIR>/gui.sock`` on POSIX (``${XDG_RUNTIME_DIR}/prime-agent-desktop/gui.sock``
   on Linux when ``XDG_RUNTIME_DIR`` is set and absolute, else ``/tmp/prime-agent-desktop-<uid>/gui.sock``).
   Bare names such as ``my-gui`` become ``\\.\pipe\my-gui`` on Windows and
   ``<PA_DESKTOP_RUNTIME_DIR>/my-gui.sock`` on POSIX automatically.

Environment variables:
- ``PA_BRIDGE_SOCKET`` / ``PA_BRIDGE_PIPE``: platform-specific bridge endpoint override.
- ``PA_GUI_PIPE``: cross-platform pipe/socket name or full endpoint path.
- ``PA_GUI_PIPE_FILE``: path to a file containing the bridge endpoint path.
- ``PA_DESKTOP_RUNTIME_DIR``: POSIX private runtime directory for desktop sockets.
- ``PA_GUI_TIMEOUT``: default request timeout in seconds (default ``15``).

Five common examples
--------------------
Example 1 - inspect before you touch (recommended first call)::

    import gui
    print(gui.list_agents())
    print(gui.list_panes())

Example 2 - focus an agent by name, index, or session_id prefix::

    gui.focus_agent("reviewer")          # fuzzy name match
    gui.focus_agent(1)                   # index in list_agents()
    gui.focus_agent("01a2b244-4934")     # session_id / activeSessionId prefix

Example 3 - switch layout preset and undo only that agent action::

    res = gui.layout("command")          # "focus" | "command" | "debug"
    gui.undo(token=res.get("undo_token"))

Example 4 - split a pane, then restore theme query or switch theme::

    gui.split(direction="right", agent="metrics")
    print(gui.theme())                   # current theme name, e.g. "Neutral Graphite"
    gui.theme("Trans Kawaii")            # switch theme by name

Example 5 - mount a live interactive card and push updates::

    card = gui.show_card({
        "title": "Benchmark",
        "body": [{"kind": "metric", "label": "p99", "value": "42 ms"}],
    })
    cid = card["card_id"]
    gui.update_card(cid, body=[{"kind": "text", "text": "Finished: p99 = 39 ms"}])
    gui.close_card(cid)

Errors
------
- ``GuiConnectionError``: pipe not found or bridge not running / disconnected.
- ``GuiTimeoutError``: request timed out (bridge or command took too long).
- ``GuiError``: bridge returned ``ok=false`` or command returned ``ok: false``
  (``err.code`` holds the bridge error code, e.g. ``"method_not_found"`` when the
  connected ``gui-host`` has not enabled the ``gui.command`` endpoint yet).

Note: ``GuiError`` with ``code == "method_not_found"`` means the transport
connected to ``gui-host`` fine, but that ``gui-host`` build only serves daemon
methods and needs the ``gui.command`` bridge handler enabled.
"""

from __future__ import annotations

import difflib
import json
import os
import posixpath
import queue
import socket
import sys
import tempfile
import threading
import time
import uuid
from typing import Any, Callable

__version__ = "0.1.0"

__all__ = [
    "connect",
    "close",
    "request",
    "command",
    "state",
    "get_state",
    "ui_state",
    "list_panes",
    "list_agents",
    "focus_agent",
    "layout",
    "set_layout",
    "split",
    "split_pane",
    "move_pane",
    "swap_agent_in_slot",
    "close_pane",
    "theme",
    "set_theme",
    "verbosity",
    "set_verbosity",
    "context_visibility",
    "set_context_visibility",
    "open_session",
    "new_session",
    "show_card",
    "mount_widget",
    "update_card",
    "close_card",
    "toast",
    "show_toast",
    "undo",
    "list_commands",
    "on_event",
    "GuiError",
    "GuiTimeoutError",
    "GuiConnectionError",
]

DEFAULT_TIMEOUT = 15.0
_TIMEOUT = float(os.environ.get("PA_GUI_TIMEOUT", DEFAULT_TIMEOUT) or DEFAULT_TIMEOUT)


class GuiError(RuntimeError):
    """A command failed on the GUI bridge or returned ``ok: false``."""

    def __init__(self, message: str, code: str = "gui_error", details: Any = None) -> None:
        super().__init__(message)
        self.code = code
        self.details = details


class GuiTimeoutError(TimeoutError):
    """Raised when a response does not arrive within the timeout."""


class GuiConnectionError(ConnectionError):
    """Raised when the GUI bridge pipe/socket cannot be opened or drops."""


def _current_uid() -> int:
    getuid = getattr(os, "getuid", None)
    return int(getuid()) if callable(getuid) else 0


def _desktop_runtime_dir(
    *,
    env: dict[str, str] | os._Environ[str] | None = None,
    os_name: str | None = None,
    platform: str | None = None,
    uid: int | None = None,
) -> str:
    cur_os = os.name if os_name is None else os_name
    if cur_os == "nt":
        return ""
    cur_env = os.environ if env is None else env
    cur_platform = sys.platform if platform is None else platform
    cur_uid = _current_uid() if uid is None else uid

    explicit = (cur_env.get("PA_DESKTOP_RUNTIME_DIR") or "").strip()
    if explicit:
        return posixpath.normpath(explicit)
    if cur_platform.startswith("linux"):
        xdg_runtime = (cur_env.get("XDG_RUNTIME_DIR") or "").strip()
        if xdg_runtime and posixpath.isabs(xdg_runtime):
            return posixpath.join(xdg_runtime, "prime-agent-desktop")
    return f"/tmp/prime-agent-desktop-{cur_uid}"


def _default_pipe_path(
    *,
    env: dict[str, str] | os._Environ[str] | None = None,
    os_name: str | None = None,
    platform: str | None = None,
    uid: int | None = None,
) -> str:
    cur_os = os.name if os_name is None else os_name
    if cur_os == "nt":
        return r"\\.\pipe\prime-agent-gui-desktop"
    return posixpath.join(
        _desktop_runtime_dir(env=env, os_name=cur_os, platform=platform, uid=uid),
        "gui.sock",
    )


def _normalize_pipe(
    path: str,
    *,
    env: dict[str, str] | os._Environ[str] | None = None,
    os_name: str | None = None,
    platform: str | None = None,
    uid: int | None = None,
) -> str:
    path = path.strip()
    if not path:
        return ""
    cur_os = os.name if os_name is None else os_name
    if cur_os == "nt":
        if not path.startswith("\\\\") and "/" not in path and "\\" not in path:
            return "\\\\.\\pipe\\" + path
        return path
    if "/" not in path and "\\" not in path:
        file_name = path if path.endswith(".sock") else f"{path}.sock"
        return posixpath.join(
            _desktop_runtime_dir(env=env, os_name=cur_os, platform=platform, uid=uid),
            file_name,
        )
    return path


def _resolve_pipe(
    pipe: str | None = None,
    *,
    env: dict[str, str] | os._Environ[str] | None = None,
    os_name: str | None = None,
    platform: str | None = None,
    uid: int | None = None,
) -> str:
    cur_env = os.environ if env is None else env
    cur_os = os.name if os_name is None else os_name
    kw = dict(env=cur_env, os_name=cur_os, platform=platform, uid=uid)

    if pipe and pipe.strip():
        return _normalize_pipe(pipe, **kw)
    platform_alias = cur_env.get("PA_BRIDGE_PIPE") if cur_os == "nt" else cur_env.get("PA_BRIDGE_SOCKET")
    if platform_alias and platform_alias.strip():
        return _normalize_pipe(platform_alias, **kw)
    env_pipe = cur_env.get("PA_GUI_PIPE")
    if env_pipe and env_pipe.strip():
        return _normalize_pipe(env_pipe, **kw)
    pipe_file = (cur_env.get("PA_GUI_PIPE_FILE") or "").strip()
    if pipe_file and os.path.isfile(pipe_file):
        try:
            with open(pipe_file, "r", encoding="utf-8") as fh:
                val = fh.read().strip()
            if val:
                return _normalize_pipe(val, **kw)
        except OSError:
            pass
    return _default_pipe_path(**kw)


class _WinNamedPipeStream:
    """Windows Named Pipe driven by one owner IO thread (no ReadFile blocking).

    Mirrors the desktop's ``bridge_client.rs``: ``PeekNamedPipe`` runs first and
    ``ReadFile`` only consumes bytes already in the pipe buffer. One IO thread
    performs both ``ReadFile`` and ``WriteFile`` so they never contend on the
    Windows synchronous file-object lock. ``close()`` flips a flag and the IO
    thread closes the handle itself when it exits (no cross-thread handle race).
    """

    GENERIC_READ = 0x80000000
    GENERIC_WRITE = 0x40000000
    OPEN_EXISTING = 3
    FILE_ATTRIBUTE_NORMAL = 0x00000080

    def __init__(self, path: str, open_timeout: float = 5.0) -> None:
        import ctypes
        from ctypes import wintypes

        self._ct = ctypes
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        self._k32 = k32

        k32.WaitNamedPipeW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
        k32.WaitNamedPipeW.restype = wintypes.BOOL
        k32.CreateFileW.argtypes = [
            wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p,
            wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
        ]
        k32.CreateFileW.restype = wintypes.HANDLE
        k32.PeekNamedPipe.argtypes = [
            wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(wintypes.DWORD),
        ]
        k32.PeekNamedPipe.restype = wintypes.BOOL
        k32.ReadFile.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p]
        k32.ReadFile.restype = wintypes.BOOL
        k32.WriteFile.argtypes = k32.ReadFile.argtypes
        k32.WriteFile.restype = wintypes.BOOL
        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        k32.CloseHandle.restype = wintypes.BOOL

        wide = ctypes.create_unicode_buffer(path)
        deadline = time.monotonic() + open_timeout
        handle = wintypes.HANDLE(-1).value
        invalid = wintypes.HANDLE(-1).value
        while True:
            rem_ms = int(max(0.0, deadline - time.monotonic()) * 1000)
            k32.WaitNamedPipeW(wide, min(rem_ms, 200))
            handle = k32.CreateFileW(
                wide,
                self.GENERIC_READ | self.GENERIC_WRITE,
                0,
                None,
                self.OPEN_EXISTING,
                self.FILE_ATTRIBUTE_NORMAL,
                None,
            )
            if handle and handle != invalid:
                break
            err = ctypes.get_last_error()
            if err not in (231, 2, 3) or time.monotonic() >= deadline:  # busy / not found
                raise GuiConnectionError(
                    f"Cannot open GUI pipe {path!r} (WinError {err}). Is Prime Agent Desktop running?"
                )
            time.sleep(0.05)

        self._handle = handle
        self._tx: queue.Queue[bytes] = queue.Queue()
        self._rx: queue.Queue[Any] = queue.Queue()
        self._closed = threading.Event()
        self._thread = threading.Thread(target=self._owner_loop, name="pa-gui-pipe-io", daemon=True)
        self._thread.start()

    def _owner_loop(self) -> None:
        ct = self._ct
        k32 = self._k32
        handle = self._handle
        pending = bytearray()
        try:
            while not self._closed.is_set():
                did_work = False
                if not pending:
                    try:
                        pending.extend(self._tx.get_nowait())
                    except queue.Empty:
                        pass
                if pending:
                    chunk = bytes(pending[:65536])
                    written = ct.c_ulong(0)
                    buf = (ct.c_ubyte * len(chunk)).from_buffer_copy(chunk)
                    ok = k32.WriteFile(handle, buf, len(chunk), ct.byref(written), None)
                    if not ok or written.value == 0:
                        self._rx.put(GuiConnectionError(f"GUI pipe write failed (WinError {ct.get_last_error()})"))
                        return
                    del pending[: int(written.value)]
                    did_work = True

                avail = ct.c_ulong(0)
                if k32.PeekNamedPipe(handle, None, 0, None, ct.byref(avail), None) and avail.value > 0:
                    n = min(int(avail.value), 65536)
                    buf = (ct.c_ubyte * n)()
                    read_n = ct.c_ulong(0)
                    if k32.ReadFile(handle, buf, n, ct.byref(read_n), None) and read_n.value > 0:
                        self._rx.put(bytes(buf[: read_n.value]))
                        did_work = True

                if not did_work:
                    time.sleep(0.004)
        except Exception as exc:
            self._rx.put(exc)
        finally:
            try:
                k32.CloseHandle(handle)
            except Exception:
                pass

    def read(self, n: int, timeout: float = 0.5) -> bytes:
        try:
            item = self._rx.get(timeout=timeout)
        except queue.Empty:
            return b""
        if isinstance(item, BaseException):
            raise item
        return item

    def write(self, data: bytes) -> int:
        if self._closed.is_set():
            raise GuiConnectionError("GUI pipe is closed")
        self._tx.put(bytes(data))
        return len(data)

    def close(self) -> None:
        self._closed.set()


class _PosixStream:
    def __init__(self, path: str, open_timeout: float = 5.0) -> None:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(open_timeout)
        try:
            s.connect(path)
        except OSError as exc:
            s.close()
            raise GuiConnectionError(f"Cannot connect to GUI socket {path!r}: {exc}. Is Prime Agent Desktop running?") from exc
        s.settimeout(0.5)
        self._s = s
        self._closed = False

    def write(self, data: bytes) -> int:
        if self._closed:
            raise GuiConnectionError("GUI socket is closed")
        try:
            self._s.sendall(data)
            return len(data)
        except OSError as exc:
            raise GuiConnectionError(f"GUI socket write failed: {exc}") from exc

    def read(self, n: int, timeout: float = 0.5) -> bytes:
        self._s.settimeout(timeout)
        try:
            data = self._s.recv(n)
        except socket.timeout:
            return b""
        except OSError as exc:
            if self._closed:
                raise GuiConnectionError("GUI socket closed") from exc
            raise GuiConnectionError(f"GUI socket read failed: {exc}") from exc
        if not data:
            raise GuiConnectionError("GUI socket closed by peer")
        return data

    def close(self) -> None:
        self._closed = True
        try:
            self._s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self._s.close()
        except OSError:
            pass


def _open_stream(path: str, open_timeout: float = 5.0) -> Any:
    if os.name == "nt":
        return _WinNamedPipeStream(path, open_timeout)
    return _PosixStream(path, open_timeout)


class _Connection:
    def __init__(self, pipe: str) -> None:
        self.pipe = pipe
        self._stream: Any = None
        self._lock = threading.Lock()
        self._pending_lock = threading.Lock()
        self._pending: dict[str, queue.Queue] = {}
        self._listeners: list[Callable[[dict[str, Any]], None]] = []
        self._closed = True
        self._seq = 0
        self._buf = bytearray()

    def ensure_open(self, open_timeout: float = 5.0) -> None:
        with self._lock:
            if not self._closed and self._stream is not None:
                return
            self._stream = _open_stream(self.pipe, open_timeout)
            self._closed = False
            self._buf = bytearray()
            t = threading.Thread(target=self._reader_loop, name="pa-gui-pipe-reader", daemon=True)
            t.start()

    @property
    def is_open(self) -> bool:
        return not self._closed and self._stream is not None

    def add_listener(self, callback: Callable[[dict[str, Any]], None]) -> Callable[[], None]:
        with self._pending_lock:
            self._listeners.append(callback)

        def remove() -> None:
            with self._pending_lock:
                if callback in self._listeners:
                    self._listeners.remove(callback)

        return remove

    def _reader_loop(self) -> None:
        stream = self._stream
        try:
            while not self._closed and stream is self._stream:
                try:
                    chunk = stream.read(65536)
                except GuiConnectionError:
                    raise
                except Exception:
                    if self._closed or stream is not self._stream:
                        break
                    continue
                if not chunk:
                    if self._closed or stream is not self._stream:
                        break
                    continue
                self._buf.extend(chunk)
                while True:
                    idx = self._buf.find(b"\n")
                    if idx == -1:
                        break
                    raw = bytes(self._buf[:idx]).rstrip(b"\r")
                    del self._buf[: idx + 1]
                    if raw.strip():
                        self._dispatch_line(raw)
                if len(self._buf) > 32 * 1024 * 1024:
                    break
        except Exception as exc:
            self._fail_all(exc)
            return
        self._fail_all(GuiConnectionError(f"GUI pipe connection closed ({self.pipe})"))

    def _dispatch_line(self, raw: bytes) -> None:
        try:
            msg = json.loads(raw.decode("utf-8"))
        except (ValueError, UnicodeDecodeError):
            return
        if not isinstance(msg, dict):
            return
        mid = msg.get("id")
        if mid is not None and ("ok" in msg or "result" in msg or "error" in msg):
            with self._pending_lock:
                q = self._pending.pop(str(mid), None)
            if q is not None:
                q.put(msg)
        elif "event" in msg:
            with self._pending_lock:
                listeners = list(self._listeners)
            for cb in listeners:
                try:
                    cb(msg)
                except Exception:
                    pass

    def _fail_all(self, exc: Exception) -> None:
        self.close()
        with self._pending_lock:
            pending = list(self._pending.values())
            self._pending.clear()
        for q in pending:
            q.put(exc)

    def call(self, method: str, params: dict[str, Any], timeout: float) -> Any:
        self.ensure_open()
        self._seq += 1
        req_id = f"py-{os.getpid()}-{uuid.uuid4().hex[:12]}"
        frame = json.dumps({"id": req_id, "method": method, "params": params}, ensure_ascii=False, separators=(",", ":")) + "\n"
        q: queue.Queue = queue.Queue(maxsize=1)
        with self._pending_lock:
            self._pending[req_id] = q
        try:
            self._stream.write(frame.encode("utf-8"))
        except Exception:
            with self._pending_lock:
                self._pending.pop(req_id, None)
            raise
        try:
            item = q.get(timeout=timeout)
        except queue.Empty as exc:
            with self._pending_lock:
                self._pending.pop(req_id, None)
            raise GuiTimeoutError(f"GUI request {method!r} (id={req_id}) timed out after {timeout:.1f}s") from exc
        if isinstance(item, BaseException):
            raise item
        if not isinstance(item, dict):
            raise GuiError(f"Unexpected response frame for {method!r}: {item!r}")
        if item.get("ok") is False:
            err = item.get("error")
            if isinstance(err, dict):
                raise GuiError(str(err.get("message") or err), code=str(err.get("code") or "gui_error"), details=err)
            raise GuiError(str(err or "GUI request failed"), details=err)
        result = item.get("result")
        if isinstance(result, dict) and result.get("ok") is False:
            err = result.get("error")
            code = "gui_error"
            msg = result.get("message")
            if isinstance(err, dict):
                code = str(err.get("code") or code)
                msg = str(err.get("message") or msg or err)
            elif isinstance(err, str):
                msg = err
                code = str(result.get("code") or code)
            raise GuiError(msg or f"GUI command failed: {result!r}", code=code, details=result)
        return result

    def close(self) -> None:
        with self._lock:
            self._closed = True
            s, self._stream = self._stream, None
        if s is not None:
            try:
                s.close()
            except Exception:
                pass


_CONNS_LOCK = threading.Lock()
_CONNS: dict[str, _Connection] = {}


def _get_conn(pipe: str | None = None, connect_now: bool = True) -> _Connection:
    path = _resolve_pipe(pipe)
    with _CONNS_LOCK:
        conn = _CONNS.get(path)
        if conn is None:
            conn = _Connection(path)
            _CONNS[path] = conn
    if connect_now:
        conn.ensure_open()
    return conn


def connect(pipe: str | None = None, timeout: float = 5.0) -> dict[str, Any]:
    """Open (or reuse) the persistent connection to ``gui-host`` and return status info.

    Args:
        pipe: Optional full pipe path (``\\\\.\\pipe\\...``), bare pipe name, or POSIX socket path.
        timeout: Open timeout in seconds.

    Returns:
        ``{"ok": True, "pipe": <resolved pipe path>, "connected": True}``.
    """
    path = _resolve_pipe(pipe)
    conn = _get_conn(path, connect_now=False)
    conn.ensure_open(open_timeout=timeout)
    return {"ok": True, "pipe": path, "connected": True}


def close() -> None:
    """Close all cached GUI pipe connections held by this Python process."""
    with _CONNS_LOCK:
        conns = list(_CONNS.values())
        _CONNS.clear()
    for c in conns:
        c.close()


def on_event(callback: Callable[[dict[str, Any]], None], pipe: str | None = None) -> Callable[[], None]:
    """Subscribe to pushed bridge notifications (``{"event": ..., "data": ...}``).

    Returns an unsubscribe callable. Events arrive on the background reader
    thread, so keep the callback short and never call blocking GUI commands
    synchronously inside it.
    """
    return _get_conn(pipe).add_listener(callback)


def request(method: str, params: dict[str, Any] | None = None, *, pipe: str | None = None, timeout: float | None = None) -> Any:
    """Send one raw JSON-RPC request frame to ``gui-host``.

    Args:
        method: JSON-RPC method name, e.g. ``"gui.command"``, ``"sessions.list"``.
        params: JSON-serializable parameter dict.
        pipe: Optional pipe override (useful when multiple GUI instances run).
        timeout: Response timeout in seconds (default 15s, or ``PA_GUI_TIMEOUT``).
    """
    t = float(timeout) if timeout is not None else _TIMEOUT
    return _get_conn(pipe).call(method, params or {}, t)


def _new_idempotency_key(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:12]}"


def command(name: str, params: dict[str, Any] | None = None, *, pipe: str | None = None, timeout: float | None = None, idempotency_key: str | None = None) -> dict[str, Any]:
    """Dispatch a unified GUI command (the same entry point used by buttons and shortcuts).

    The bridge receives ``method="gui.command"`` with
    ``params={"command": name, "params": {...}, "actor": "model:gui-python", "idempotency_key": ...}``.
    """
    body: dict[str, Any] = dict(params or {})
    envelope: dict[str, Any] = {
        "command": name,
        "params": body,
        "actor": "model:gui-python",
        "idempotency_key": idempotency_key or _new_idempotency_key(name),
    }
    res = request("gui.command", envelope, pipe=pipe, timeout=timeout)
    if isinstance(res, dict):
        return res
    return {"ok": True, "result": res}


def state(*, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Return the full UI state snapshot: theme, verbosity, preset, focused agent, panes, cards."""
    return command("get_ui_state", {}, pipe=pipe, timeout=timeout)


get_state = state
ui_state = state


def list_panes(*, pipe: str | None = None, timeout: float | None = None) -> Any:
    """List tiled panes with ``pane_id``, kind, bound agent, tabs, and focused flag.

    Also includes ``layout_tree`` when provided by the desktop app.
    """
    res = command("list_panes", {}, pipe=pipe, timeout=timeout)
    if isinstance(res, dict) and "panes" in res and len(res) <= 2 and isinstance(res["panes"], list) and "ok" not in res:
        return res["panes"]
    return res


def list_agents(*, pipe: str | None = None, timeout: float | None = None) -> Any:
    """List agents visible in the GUI (name, session_id/activeSessionId, status, model, cwd)."""
    res = command("list_agents", {}, pipe=pipe, timeout=timeout)
    if isinstance(res, dict) and "agents" in res and len(res) <= 2 and isinstance(res["agents"], list) and "ok" not in res:
        return res["agents"]
    return res


def _as_agent_list(raw: Any) -> list[dict[str, Any]]:
    if isinstance(raw, list):
        return [x for x in raw if isinstance(x, dict)]
    if isinstance(raw, dict):
        for key in ("agents", "sessions", "items"):
            if isinstance(raw.get(key), list):
                return [x for x in raw[key] if isinstance(x, dict)]
    return []


def _agent_label(a: dict[str, Any]) -> str:
    for k in ("name", "sessionName", "short_name", "title", "label"):
        v = a.get(k)
        if isinstance(v, str) and v:
            return v
    sid = a.get("activeSessionId") or a.get("sessionId") or a.get("id") or "?"
    return str(sid)[:12]


def _agent_id(a: dict[str, Any]) -> str:
    for k in ("sessionId", "activeSessionId", "id", "agent_id"):
        v = a.get(k)
        if v is not None and str(v):
            return str(v)
    return ""


def _resolve_agent_target(target: str | int, agents: list[dict[str, Any]]) -> tuple[str, dict[str, Any]]:
    s = str(target).strip()
    # 1. exact sessionId / activeSessionId / id match
    exact_id = [a for a in agents if s in {_agent_id(a), str(a.get("activeSessionId") or ""), str(a.get("sessionId") or ""), str(a.get("id") or "")}]
    if len(exact_id) == 1:
        return _agent_id(exact_id[0]), exact_id[0]
    # 2. numeric index: prefer exact 1-based and 0-based disambiguation -> use 0-based index if in range
    if isinstance(target, int) or s.lstrip("-").isdigit():
        idx = int(s)
        if 0 <= idx < len(agents):
            return _agent_id(agents[idx]), agents[idx]
        if 1 <= idx <= len(agents):
            return _agent_id(agents[idx - 1]), agents[idx - 1]
    # 3. exact name (case-insensitive)
    sl = s.lower()
    exact_name = [a for a in agents if _agent_label(a).lower() == sl]
    if len(exact_name) == 1:
        return _agent_id(exact_name[0]), exact_name[0]
    # 4. session id prefix
    pref = [a for a in agents if _agent_id(a).lower().startswith(sl) or str(a.get("activeSessionId") or "").lower().startswith(sl)]
    if len(pref) == 1:
        return _agent_id(pref[0]), pref[0]
    # 5. name substring
    sub = [a for a in agents if sl in _agent_label(a).lower()]
    if len(sub) == 1:
        return _agent_id(sub[0]), sub[0]
    candidates = sub or pref or exact_name
    if not candidates:
        scored: list[tuple[float, dict[str, Any]]] = []
        for a in agents:
            names = [_agent_label(a), str(a.get("name") or ""), str(a.get("firstMessage") or "")[:60], str(a.get("cwd") or "")]
            best = 0.0
            for n in names:
                if n:
                    best = max(best, difflib.SequenceMatcher(None, sl, n.lower()).ratio())
            if best >= 0.45:
                scored.append((best, a))
        scored.sort(key=lambda x: x[0], reverse=True)
        if scored and (len(scored) == 1 or scored[0][0] - scored[1][0] > 0.08):
            return _agent_id(scored[0][1]), scored[0][1]
        candidates = [a for _, a in scored[:5]]
    if candidates:
        summary = [f"{_agent_label(a)} (index={agents.index(a)}, id={_agent_id(a)[:12]})" for a in candidates[:6]]
        raise GuiError(
            f"Ambiguous agent target {target!r}; matches: " + "; ".join(summary),
            code="ambiguous_agent",
            details=candidates,
        )
    raise GuiError(
        f"No agent matches {target!r}. Available: "
        + "; ".join(f"{_agent_label(a)} [{i}]" for i, a in enumerate(agents[:12])),
        code="agent_not_found",
    )


def focus_agent(target: str | int, *, pane_id: str | None = None, placement: str | None = None, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Focus an agent by fuzzy name, list index, or session_id / activeSessionId prefix.

    Matching runs locally against ``list_agents()`` for precise matching and helpful
    error messages, then sends the resolved ``sessionId`` to the desktop. If the
    agent list cannot be queried, the raw ``target`` is forwarded to the desktop
    resolver so the call still works.

    Args:
        target: Name, substring, integer index, or session id prefix.
        pane_id: Optional specific conversation slot to bind/focus.
        placement: Optional placement hint (``"existing"``, ``"split_right"``, ``"auto"``).
    """
    params: dict[str, Any] = {"target": str(target)}
    if isinstance(target, int) or (isinstance(target, str) and target.strip().isdigit()):
        params["index"] = int(target)
    try:
        agents = _as_agent_list(list_agents(pipe=pipe, timeout=timeout))
    except Exception:
        agents = []
    if agents:
        resolved_id, matched = _resolve_agent_target(target, agents)
        params["target"] = resolved_id
        params["resolved_session_id"] = resolved_id
        params["matched_name"] = _agent_label(matched)
    if pane_id is not None:
        params["pane_id"] = pane_id
    if placement is not None:
        params["placement"] = placement
    return command("focus_agent", params, pipe=pipe, timeout=timeout)


_LAYOUT_ALIASES = {
    "focus": "focus",
    "command": "command",
    "debug": "debug",
    "0": "focus",
    "1": "command",
    "2": "debug",
}


def layout(name: str, *, save_current: bool = True, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Apply a layout preset: ``"focus"``, ``"command"``, or ``"debug"``.

    Layout preset changes go into ``layout_history`` and return ``undo_token``
    (when supported by the desktop app). With ``save_current=True`` (default) the
    previous tree is saved so a single undo restores your manual arrangement.
    """
    key = str(name).strip().lower()
    if key not in _LAYOUT_ALIASES:
        raise GuiError(f"Unknown layout preset {name!r}; expected one of 'focus', 'command', 'debug'", code="invalid_params")
    return command("set_layout_preset", {"preset": _LAYOUT_ALIASES[key], "name": _LAYOUT_ALIASES[key], "save_current": bool(save_current)}, pipe=pipe, timeout=timeout)


set_layout = layout


def split(direction: str = "right", agent: str | int | None = None, *, target_pane: str | None = None, ratio: float = 0.5, allow_soft_cap_exceed: bool = False, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Split a pane to create a new conversation pane.

    Args:
        direction: ``"right"``, ``"left"``, ``"down"``/``"bottom"``, or ``"up"``/``"top"``.
        agent: Optional agent target (name / index / session_id). If omitted, binds an
            unshown session or follows the focused agent's sibling per desktop rules.
        target_pane: Pane id to split (defaults to focused pane).
        ratio: Fraction for the new pane (0.1..0.9, default 0.5).
    """
    dir_map = {"right": "right", "left": "left", "down": "down", "bottom": "down", "up": "up", "top": "up", "horizontal": "right", "vertical": "down"}
    d = dir_map.get(str(direction).strip().lower())
    if d is None:
        raise GuiError(f"Invalid split direction {direction!r}; expected right/left/up/down", code="invalid_params")
    params: dict[str, Any] = {"direction": d, "ratio": float(ratio), "allow_soft_cap_exceed": bool(allow_soft_cap_exceed)}
    if target_pane is not None:
        params["target_pane"] = target_pane
        params["anchor"] = target_pane
    if agent is not None:
        params["agent"] = agent
        try:
            agents = _as_agent_list(list_agents(pipe=pipe, timeout=timeout))
        except Exception:
            agents = []
        if agents:
            try:
                resolved_id, _ = _resolve_agent_target(agent, agents)
                params["agent_id"] = resolved_id
            except GuiError:
                pass
    return command("split_pane", params, pipe=pipe, timeout=timeout)


split_pane = split


def move_pane(source_id: str, target_id: str, edge: str, *, ratio: float | None = None, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Move a pane relative to another pane (same semantics as dragging its title bar).

    Args:
        source_id: Pane id to move (or ``"focused"``).
        target_id: Destination anchor pane id.
        edge: ``"left"``, ``"right"``, ``"top"``/``"up"``, ``"bottom"``/``"down"``, or
            ``"center"``/``"swap"`` to swap the two panes.
        ratio: Optional split ratio after moving.
    """
    edge_map = {"left": "left", "right": "right", "top": "top", "up": "top", "bottom": "bottom", "down": "bottom", "center": "center", "swap": "swap"}
    e = edge_map.get(str(edge).strip().lower())
    if e is None:
        raise GuiError(f"Invalid edge {edge!r}; expected left/right/top/bottom/center(swap)", code="invalid_params")
    params: dict[str, Any] = {"source_id": source_id, "pane_id": source_id, "target_id": target_id, "anchor_pane_id": target_id, "edge": e}
    if ratio is not None:
        params["ratio"] = float(ratio)
    return command("move_pane", params, pipe=pipe, timeout=timeout)


def swap_agent_in_slot(pane_id: str, target: str | int, *, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Rebind a conversation slot (pane) to another agent without destroying the kernel."""
    params: dict[str, Any] = {"pane_id": pane_id, "target": str(target)}
    try:
        agents = _as_agent_list(list_agents(pipe=pipe, timeout=timeout))
    except Exception:
        agents = []
    if agents:
        resolved_id, _ = _resolve_agent_target(target, agents)
        params["agent_id"] = resolved_id
    else:
        params["agent_id"] = str(target)
    return command("swap_agent_in_slot", params, pipe=pipe, timeout=timeout)


def close_pane(pane_id: str = "focused", *, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Close (detach) a pane from the layout. Never kills the agent or its Python kernel.

    Undoable via ``gui.undo()`` or ``Ctrl+Shift+Z`` in the GUI.
    """
    return command("close_pane", {"pane_id": pane_id}, pipe=pipe, timeout=timeout)


def theme(name: str | None = None, *, pipe: str | None = None, timeout: float | None = None) -> Any:
    """Query or set the desktop theme.

    ``gui.theme()`` returns the current theme name string (e.g. ``"Trans Kawaii"``).
    ``gui.theme("Trans Kawaii")`` switches the theme by exact or case-insensitive
    name and returns the bridge result dict. Built-in themes include:
    ``"Neutral Graphite"``, ``"Warm Slate"``, ``"Cool Abyss"``, ``"Trans Aurora"``,
    ``"Trans Kawaii"``.
    """
    if name is None:
        s = state(pipe=pipe, timeout=timeout)
        if isinstance(s, dict):
            t = s.get("theme")
            if isinstance(t, str):
                return t
            if isinstance(t, dict) and isinstance(t.get("name"), str):
                return t["name"]
            for k in ("theme_name", "current_theme"):
                if isinstance(s.get(k), str):
                    return s[k]
        return s
    return command("set_theme", {"name": str(name)}, pipe=pipe, timeout=timeout)


set_theme = theme


def verbosity(level: str | None = None, *, pipe: str | None = None, timeout: float | None = None) -> Any:
    """Query or set transcript detail verbosity: ``"compact"``, ``"normal"``, ``"detailed"``, ``"full"``.

    When ``level`` is omitted, returns the current verbosity string.
    """
    if level is None:
        s = state(pipe=pipe, timeout=timeout)
        if isinstance(s, dict):
            for k in ("verbosity", "detail_level"):
                if isinstance(s.get(k), str):
                    return s[k]
        return s
    lv = str(level).strip().lower()
    if lv not in ("compact", "normal", "detailed", "full"):
        raise GuiError(f"Invalid verbosity {level!r}; expected compact/normal/detailed/full", code="invalid_params")
    return command("set_verbosity", {"level": lv}, pipe=pipe, timeout=timeout)


set_verbosity = verbosity


def context_visibility(visible: bool | None = None, *, mode: str | None = None, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Show/hide context bar or token/context details (or query when ``visible`` is None)."""
    params: dict[str, Any] = {}
    if visible is not None:
        params["visible"] = bool(visible)
    if mode is not None:
        params["mode"] = mode
    return command("set_context_visibility", params, pipe=pipe, timeout=timeout)


set_context_visibility = context_visibility


def open_session(session_id_or_path: str, *, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Open a saved session by ``session_id`` / ``activeSessionId`` or ``.jsonl`` file path.

    Accepts file paths (containing path separators or ending in ``.jsonl``) as well
    as session ids (resolved against daemon active and saved session lists by the bridge).
    """
    s = str(session_id_or_path)
    looks_path = s.endswith(".jsonl") or "/" in s or "\\" in s or os.path.exists(s)
    params: dict[str, Any] = {"session": s}
    if looks_path:
        params["sessionPath"] = s
    else:
        params["sessionId"] = s
    return command("open_session", params, pipe=pipe, timeout=timeout)


def new_session(cwd: str | None = None, *, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Create a new agent session (optionally in ``cwd``) and focus it in the GUI."""
    params: dict[str, Any] = {}
    if cwd is not None:
        params["cwd"] = str(cwd)
    return command("new_session", params, pipe=pipe, timeout=timeout)


def show_card(card_json: dict[str, Any] | str, *, placement: str | None = None, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Mount (or upsert) a persistent interactive card into the desktop Widget surface.

    Args:
        card_json: Card spec dict or JSON string. Fields:
            - ``id`` (or ``card_id``): stable id for updates/removal; auto-generated if omitted.
            - ``title``: card header text.
            - ``placement``: ``"tool_tab"`` (default, Widget tab beside Inspect/Trace/Graph),
              ``"drawer"`` (bottom drawer), ``"sidebar"``, or ``"overlay"``.
            - ``body``: list of declarative widget nodes, e.g.
              ``{"kind": "metric", "label": "p99", "value": "42ms"}``,
              ``{"kind": "text", "text": "..."}``, ``{"kind": "markdown", "text": "..."}``,
              ``{"kind": "progress", "value": 0.6}``,
              ``{"kind": "table", "columns": ["A"], "rows": [["1"]]}``,
              ``{"kind": "button", "label": "Ping", "action": "ping"}``.
            - ``button`` items can include ``"id"`` or ``"action"`` and optional ``"payload"`` dict.
        Button events: clicking a ``button`` item in a card pushes an event to
        ``gui.on_event(callback)`` listeners with ``{"event": "gui.card_action",
        "data": {"buttonId": ..., "payload": {"cardId": ..., ...}}}``.
    """
    if isinstance(card_json, str):
        try:
            card = json.loads(card_json)
        except ValueError as exc:
            raise GuiError(f"card_json is not valid JSON: {exc}", code="invalid_params") from exc
    elif isinstance(card_json, dict):
        card = dict(card_json)
    else:
        raise GuiError("card_json must be a dict or a JSON string", code="invalid_params")
    if not isinstance(card, dict):
        raise GuiError("card_json must decode to a JSON object", code="invalid_params")

    cid = card.get("id") or card.get("card_id") or f"card-{uuid.uuid4().hex[:10]}"
    card["id"] = str(cid)
    card.setdefault("placement", placement or "tool_tab")
    res = command("render_widget", {"action": "mount", "card": card, "card_id": str(cid), "widget": card}, pipe=pipe, timeout=timeout)
    if isinstance(res, dict) and "card_id" not in res:
        res = {**res, "card_id": str(cid)}
    return res


def mount_widget(card_id_or_spec: str | dict[str, Any], spec: dict[str, Any] | None = None, *, placement: str | None = None, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Mount a persistent widget by id and spec: ``mount_widget("metrics", {...})``.

    Also accepts ``mount_widget(spec_dict)`` as an alias for ``show_card``.
    """
    if isinstance(card_id_or_spec, dict):
        return show_card(card_id_or_spec, placement=placement, pipe=pipe, timeout=timeout)
    body = dict(spec or {})
    body.setdefault("id", str(card_id_or_spec))
    body.setdefault("title", str(card_id_or_spec))
    return show_card(body, placement=placement, pipe=pipe, timeout=timeout)


def update_card(card_id: str, *, body: list[Any] | None = None, card: dict[str, Any] | None = None, patch: dict[str, Any] | None = None, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Update an already-mounted card's ``body`` or merge ``patch`` fields into it."""
    payload: dict[str, Any] = {"action": "update", "card_id": str(card_id), "id": str(card_id)}
    if body is not None:
        payload["body"] = body
    if card is not None:
        merged = dict(card)
        merged.setdefault("id", str(card_id))
        payload["card"] = merged
        payload["widget"] = merged
    if patch:
        payload["patch"] = dict(patch)
        if "card" not in payload and "title" in patch:
            payload.setdefault("title", patch["title"])
    return command("render_widget", payload, pipe=pipe, timeout=timeout)


def close_card(card_id: str, *, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Unmount (remove) a persistent card or widget by id."""
    return command("render_widget", {"action": "close", "card_id": str(card_id), "id": str(card_id)}, pipe=pipe, timeout=timeout)


def toast(message: str, level: str = "info", *, timeout_ms: int | None = None, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Show a non-blocking toast notification in the desktop window (``info``/``warning``/``error``)."""
    params: dict[str, Any] = {"message": str(message), "level": level, "type": level}
    if timeout_ms is not None:
        params["timeout_ms"] = int(timeout_ms)
    return command("show_toast", params, pipe=pipe, timeout=timeout)


show_toast = toast


def undo(*, token: str | None = None, actor: str | None = None, steps: int = 1, pipe: str | None = None, timeout: float | None = None) -> dict[str, Any]:
    """Undo layout changes from ``layout_history``.

    Pass ``token`` (from ``split``/``move_pane``/``layout`` responses) to roll back
    that exact operation without disturbing manual user layouts, or omit to undo
    the most recent ``steps`` layout operations.
    """
    params: dict[str, Any] = {"steps": int(steps)}
    if token is not None:
        params["token"] = token
    if actor is not None:
        params["actor"] = actor
    return command("undo_layout", params, pipe=pipe, timeout=timeout)


def list_commands(*, pipe: str | None = None, timeout: float | None = None) -> Any:
    """List command names registered on the desktop command registry."""
    return command("list_commands", {}, pipe=pipe, timeout=timeout)
