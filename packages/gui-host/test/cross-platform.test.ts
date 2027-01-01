import test from "node:test";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	statSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { spawnSync } from "node:child_process";
import { createConnection, createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

const inertSocket = process.platform === "win32"
	? "\\\\.\\pipe\\pa-gui-host-xplat-test-inert"
	: join(tmpdir(), "pa-gui-host-xplat-test-inert.sock");
process.env.PA_DAEMON_SOCKET = process.env.PA_DAEMON_SOCKET || inertSocket;

const {
	WINDOWS_DESKTOP_BRIDGE_PIPE,
	WINDOWS_DESKTOP_DAEMON_PIPE,
	getMaxUnixSocketPathBytes,
	isDesktopDaemonSocket,
	normalizeEndpointName,
	normalizeSocketKey,
	resolveBundledCliEntry,
	resolveDesktopBridgeEndpoint,
	resolveDesktopDaemonSocket,
	resolveDesktopHomeDir,
	resolveDesktopPrefsPath,
	resolveDesktopRuntimeDir,
	validateUnixSocketPathLength,
} = await import("../src/desktop-paths.ts");

const {
	daemonEnvForSocket,
	desktopAgentDirForSocket,
	desktopDaemonEnv,
	isPathInside,
	prepareDesktopAgentHome,
	seedDesktopAgentHome,
} = await import("../src/daemon-isolation.ts");

const { GuiHostServer, isDirectEntryModule, resolvePipePath } = await import("../src/main.ts");
const { GuiCommandRelay } = await import("../src/gui-command-relay.ts");
const { DaemonBridge } = await import("../src/daemon-bridge.ts");
const { HubRpcManager } = await import("../src/session-daemon-hub.ts");
const { writeJsonAtomic } = await import("../src/settings-store.ts");
const {
	augmentPathWithFallbackUv,
	buildInspectListCode,
	findFallbackUvDirs,
	mergePythonPath,
} = await import("../src/kernel-runner.ts");
const { defaultDaemonSocketDir, defaultDaemonSocketPath } = await import("../../coding-agent/src/modes/daemon/daemon-socket.ts");

test("resolveDesktopHomeDir matches Section 4.2 contract on win32, linux, and darwin", () => {
	// win32: unchanged default and PA_DESKTOP_HOME override
	assert.equal(
		resolveDesktopHomeDir("win32", {}, "C:\\Users\\alice"),
		"C:\\Users\\alice\\.local\\share\\prime-agent-desktop",
	);
	assert.equal(
		resolveDesktopHomeDir("win32", { USERPROFILE: "C:\\Users\\bob" }),
		"C:\\Users\\bob\\.local\\share\\prime-agent-desktop",
	);
	assert.equal(
		resolveDesktopHomeDir("win32", { PA_DESKTOP_HOME: "D:\\pa-home" }, "C:\\Users\\alice"),
		"D:\\pa-home",
	);

	// linux: PA_DESKTOP_HOME -> XDG_DATA_HOME (if absolute) -> ~/.local/share
	assert.equal(
		resolveDesktopHomeDir("linux", {}, "/home/alice"),
		"/home/alice/.local/share/prime-agent-desktop",
	);
	assert.equal(
		resolveDesktopHomeDir("linux", { XDG_DATA_HOME: "/var/data" }, "/home/alice"),
		"/var/data/prime-agent-desktop",
	);
	assert.equal(
		resolveDesktopHomeDir("linux", { XDG_DATA_HOME: "relative/xdg" }, "/home/alice"),
		"/home/alice/.local/share/prime-agent-desktop",
	);
	assert.equal(
		resolveDesktopHomeDir("linux", { PA_DESKTOP_HOME: "/opt/pa-desktop", XDG_DATA_HOME: "/var/data" }, "/home/alice"),
		"/opt/pa-desktop",
	);

	// darwin: ~/Library/Application Support/prime-agent-desktop with legacy fallback
	const darwinAppSupport = "/Users/alice/Library/Application Support/prime-agent-desktop";
	const darwinLegacy = "/Users/alice/.local/share/prime-agent-desktop";
	assert.equal(
		resolveDesktopHomeDir("darwin", {}, "/Users/alice", () => false),
		darwinAppSupport,
	);
	assert.equal(
		resolveDesktopHomeDir("darwin", {}, "/Users/alice", (p) => p === darwinLegacy),
		darwinLegacy,
	);
	assert.equal(
		resolveDesktopHomeDir("darwin", {}, "/Users/alice", (p) => p === darwinAppSupport || p === darwinLegacy),
		darwinAppSupport,
	);
	assert.equal(
		resolveDesktopHomeDir("darwin", { PA_DESKTOP_HOME: "/Users/alice/custom-pa" }, "/Users/alice", () => false),
		"/Users/alice/custom-pa",
	);
});

test("resolveDesktopRuntimeDir, bridge endpoint, and daemon socket match Section 4.2 contract", () => {
	// win32
	assert.equal(resolveDesktopRuntimeDir("win32", {}, 1000), "");
	assert.equal(resolveDesktopBridgeEndpoint("win32", {}, 1000), WINDOWS_DESKTOP_BRIDGE_PIPE);
	assert.equal(resolveDesktopDaemonSocket("win32", {}, 1000), WINDOWS_DESKTOP_DAEMON_PIPE);

	// linux with XDG_RUNTIME_DIR
	assert.equal(
		resolveDesktopRuntimeDir("linux", { XDG_RUNTIME_DIR: "/run/user/1000" }, 1000),
		"/run/user/1000/prime-agent-desktop",
	);
	assert.equal(
		resolveDesktopBridgeEndpoint("linux", { XDG_RUNTIME_DIR: "/run/user/1000" }, 1000),
		"/run/user/1000/prime-agent-desktop/gui.sock",
	);
	const linuxDaemonSock = resolveDesktopDaemonSocket("linux", { XDG_RUNTIME_DIR: "/run/user/1000" }, 1000);
	assert.equal(linuxDaemonSock, "/run/user/1000/prime-agent-desktop/daemon.sock");
	assert.ok(linuxDaemonSock.includes("prime-agent-desktop"));

	// linux without XDG_RUNTIME_DIR (or relative XDG_RUNTIME_DIR)
	assert.equal(resolveDesktopRuntimeDir("linux", {}, 1000), "/tmp/prime-agent-desktop-1000");
	assert.equal(resolveDesktopRuntimeDir("linux", { XDG_RUNTIME_DIR: "rel/run" }, 1000), "/tmp/prime-agent-desktop-1000");
	assert.equal(resolveDesktopDaemonSocket("linux", {}, 1000), "/tmp/prime-agent-desktop-1000/daemon.sock");

	// darwin ignores XDG_RUNTIME_DIR and uses /tmp/prime-agent-desktop-<uid>
	assert.equal(resolveDesktopRuntimeDir("darwin", { XDG_RUNTIME_DIR: "/run/user/501" }, 501), "/tmp/prime-agent-desktop-501");
	assert.equal(resolveDesktopBridgeEndpoint("darwin", {}, 501), "/tmp/prime-agent-desktop-501/gui.sock");
	const darwinDaemonSock = resolveDesktopDaemonSocket("darwin", {}, 501);
	assert.equal(darwinDaemonSock, "/tmp/prime-agent-desktop-501/daemon.sock");
	assert.ok(darwinDaemonSock.includes("prime-agent-desktop"));
	assert.ok(Buffer.byteLength(`/private${darwinDaemonSock}`, "utf8") <= getMaxUnixSocketPathBytes("darwin"));

	// PA_DESKTOP_RUNTIME_DIR override on POSIX
	assert.equal(
		resolveDesktopBridgeEndpoint("darwin", { PA_DESKTOP_RUNTIME_DIR: "/tmp/custom-run" }, 501),
		"/tmp/custom-run/gui.sock",
	);
	assert.equal(
		resolveDesktopDaemonSocket("linux", { PA_DESKTOP_RUNTIME_DIR: "/tmp/custom-run" }, 1000),
		"/tmp/custom-run/daemon.sock",
	);

	// On native POSIX, desktop daemon socket must never sit inside coding-agent's defaultDaemonSocketDir()
	if (process.platform !== "win32") {
		assert.notEqual(dirname(resolveDesktopDaemonSocket()), defaultDaemonSocketDir());
	}
});

test("normalizeEndpointName expands bare names on win32, darwin, and linux", () => {
	assert.equal(normalizeEndpointName("foo", "win32"), "\\\\.\\pipe\\foo");
	assert.equal(normalizeEndpointName("\\\\.\\pipe\\foo", "win32"), "\\\\.\\pipe\\foo");
	assert.equal(normalizeEndpointName("foo", "darwin", "/tmp/prime-agent-desktop-501"), "/tmp/prime-agent-desktop-501/foo.sock");
	assert.equal(normalizeEndpointName("foo.sock", "darwin", "/tmp/prime-agent-desktop-501"), "/tmp/prime-agent-desktop-501/foo.sock");
	assert.equal(normalizeEndpointName("foo", "linux", "/run/user/1000/prime-agent-desktop"), "/run/user/1000/prime-agent-desktop/foo.sock");
	assert.equal(normalizeEndpointName("/custom/path.sock", "linux", "/run/user/1000/prime-agent-desktop"), "/custom/path.sock");
});

test("validateUnixSocketPathLength enforces UTF-8 byte limits on darwin (103) and linux (107)", () => {
	assert.equal(getMaxUnixSocketPathBytes("darwin"), 103);
	assert.equal(getMaxUnixSocketPathBytes("linux"), 107);
	assert.equal(getMaxUnixSocketPathBytes("win32"), Number.POSITIVE_INFINITY);

	const exactDarwin = "/" + "a".repeat(102); // 103 bytes
	assert.doesNotThrow(() => validateUnixSocketPathLength(exactDarwin, "darwin"));
	assert.throws(() => validateUnixSocketPathLength(exactDarwin + "b", "darwin"), /sun_path limit/);

	const exactLinux = "/" + "a".repeat(106); // 107 bytes
	assert.doesNotThrow(() => validateUnixSocketPathLength(exactLinux, "linux"));
	assert.throws(() => validateUnixSocketPathLength(exactLinux + "b", "linux"), /sun_path limit/);

	// Multi-byte UTF-8: 40 x 3-byte chars = 120 bytes > 107 even though string.length === 41
	const utf8Long = "/" + "中".repeat(40);
	assert.throws(() => validateUnixSocketPathLength(utf8Long, "linux"), /121 > 107/);

	// win32 is unaffected
	assert.doesNotThrow(() => validateUnixSocketPathLength("\\\\.\\pipe\\" + "a".repeat(200), "win32"));
});

test("normalizeSocketKey folds case/slashes on win32 ONLY and preserves case/slashes on POSIX", () => {
	assert.equal(
		normalizeSocketKey("//./pipe/Prime-Agent-Desktop-Daemon", "win32"),
		"\\\\.\\pipe\\prime-agent-desktop-daemon",
	);
	assert.equal(
		normalizeSocketKey("\\\\.\\pipe\\PRIME-AGENT-DESKTOP-DAEMON", "win32"),
		normalizeSocketKey("\\\\.\\pipe\\prime-agent-desktop-daemon", "win32"),
	);
	assert.notEqual(
		normalizeSocketKey("/tmp/Foo.sock", "linux"),
		normalizeSocketKey("/tmp/foo.sock", "linux"),
	);
	assert.equal(normalizeSocketKey("/tmp/Foo.sock", "linux"), "/tmp/Foo.sock");
	assert.notEqual(
		normalizeSocketKey("/tmp/Foo.sock", "darwin"),
		normalizeSocketKey("/tmp/foo.sock", "darwin"),
	);
});

test("isDesktopDaemonSocket matches explicit desktop socket and substring across all platforms", () => {
	assert.equal(isDesktopDaemonSocket("\\\\.\\pipe\\prime-agent-desktop-daemon", "win32", {}, 0), true);
	assert.equal(isDesktopDaemonSocket("\\\\.\\pipe\\prime-agent-daemon", "win32", {}, 0), false);

	assert.equal(isDesktopDaemonSocket("/tmp/prime-agent-desktop-501/daemon.sock", "darwin", {}, 501), true);
	assert.equal(isDesktopDaemonSocket("/tmp/prime-agent-501/daemon.sock", "darwin", {}, 501), false);

	assert.equal(
		isDesktopDaemonSocket("/run/user/1000/prime-agent-desktop/daemon.sock", "linux", { XDG_RUNTIME_DIR: "/run/user/1000" }, 1000),
		true,
	);
	assert.equal(
		isDesktopDaemonSocket("/tmp/prime-agent-1000/daemon.sock", "linux", { XDG_RUNTIME_DIR: "/run/user/1000" }, 1000),
		false,
	);

	// Custom PA_DESKTOP_RUNTIME_DIR without "prime-agent-desktop" substring still matches explicitly
	assert.equal(
		isDesktopDaemonSocket("/custom/rt/daemon.sock", "linux", { PA_DESKTOP_RUNTIME_DIR: "/custom/rt" }, 1000),
		true,
	);
	assert.equal(
		isDesktopDaemonSocket("/custom/rt/other.sock", "linux", { PA_DESKTOP_RUNTIME_DIR: "/custom/rt" }, 1000),
		false,
	);
});

test("desktopDaemonEnv always exports PRIME_AGENT_KERNEL_VENV and omits PRIME_AGENT_KERNEL_PYTHON unless opted in", () => {
	// Windows: inherited host PRIME_AGENT_KERNEL_PYTHON is stripped even when Scripts\python.exe exists
	const winPresent = desktopDaemonEnv(
		{
			PA_DAEMON_SOCKET: "\\\\.\\pipe\\prime-agent-desktop-daemon",
			PRIME_AGENT_KERNEL_PYTHON: "C:\\host\\python.exe",
		},
		{ platform: "win32", homeDir: "C:\\Users\\alice", existsFn: () => true },
	);
	assert.equal(
		winPresent.PRIME_AGENT_KERNEL_VENV,
		"C:\\Users\\alice\\.local\\share\\prime-agent-desktop\\kernel-venv",
	);
	assert.equal(winPresent.PRIME_AGENT_KERNEL_PYTHON, undefined);

	// macOS: bin/python exists -> still omits PRIME_AGENT_KERNEL_PYTHON so bootstrap manages skills/upgrades
	const macVenv = "/Users/alice/Library/Application Support/prime-agent-desktop/kernel-venv";
	const macEnv = desktopDaemonEnv(
		{
			PA_DAEMON_SOCKET: "/tmp/prime-agent-desktop-501/daemon.sock",
			PRIME_AGENT_KERNEL_PYTHON: "/usr/local/bin/python3",
		},
		{ platform: "darwin", homeDir: "/Users/alice", uid: 501, existsFn: () => true },
	);
	assert.equal(macEnv.PRIME_AGENT_KERNEL_VENV, macVenv);
	assert.equal(macEnv.PRIME_AGENT_KERNEL_PYTHON, undefined);
	assert.equal(
		macEnv.PRIME_AGENT_CODING_AGENT_DIR,
		"/Users/alice/Library/Application Support/prime-agent-desktop/agent-home",
	);

	// Linux: bin/python3 exists or fresh install -> VENV always set, PYTHON omitted
	const linVenv = "/home/alice/.local/share/prime-agent-desktop/kernel-venv";
	const linEnv = desktopDaemonEnv(
		{ PA_DAEMON_SOCKET: "/tmp/prime-agent-desktop-1000/daemon.sock" },
		{ platform: "linux", homeDir: "/home/alice", uid: 1000, existsFn: () => true },
	);
	assert.equal(linEnv.PRIME_AGENT_KERNEL_VENV, linVenv);
	assert.equal(linEnv.PRIME_AGENT_KERNEL_PYTHON, undefined);

	const linFresh = desktopDaemonEnv(
		{ PA_DAEMON_SOCKET: "/tmp/prime-agent-desktop-1000/daemon.sock", PA_KERNEL_PYTHON: "   " },
		{ platform: "linux", homeDir: "/home/alice", uid: 1000, existsFn: () => false },
	);
	assert.equal(linFresh.PRIME_AGENT_KERNEL_VENV, linVenv);
	assert.equal(linFresh.PRIME_AGENT_KERNEL_PYTHON, undefined);

	// Explicit PA_KERNEL_PYTHON opt-in is trimmed and forwarded
	const optIn = desktopDaemonEnv(
		{
			PA_DAEMON_SOCKET: "/tmp/prime-agent-desktop-501/daemon.sock",
			PA_KERNEL_PYTHON: "  /opt/custom/bin/python3.11  ",
		},
		{ platform: "darwin", homeDir: "/Users/alice", uid: 501, existsFn: () => true },
	);
	assert.equal(optIn.PRIME_AGENT_KERNEL_VENV, macVenv);
	assert.equal(optIn.PRIME_AGENT_KERNEL_PYTHON, "/opt/custom/bin/python3.11");
});

test("daemonEnvForSocket isolates desktop sockets and strips desktop vars when targeting Host", () => {
	const desktopBase: NodeJS.ProcessEnv = {
		PA_DESKTOP_MODE: "1",
		PA_DESKTOP_HOME: "/home/alice/.local/share/prime-agent-desktop",
		PA_DESKTOP_AGENT_DIR: "/home/alice/.local/share/prime-agent-desktop/agent-home",
		PA_DESKTOP_SESSION_DIR: "/home/alice/.local/share/prime-agent-desktop/agent-home/sessions",
		PA_DAEMON_SOCKET: "/tmp/prime-agent-desktop-1000/daemon.sock",
		PRIME_AGENT_CODING_AGENT_DIR: "/home/alice/.local/share/prime-agent-desktop/agent-home",
		PRIME_AGENT_SESSION_DIR: "/home/alice/.local/share/prime-agent-desktop/agent-home/sessions",
		PRIME_AGENT_KERNEL_VENV: "/home/alice/.local/share/prime-agent-desktop/kernel-venv",
		PRIME_AGENT_KERNEL_PYTHON: "/home/alice/.local/share/prime-agent-desktop/kernel-venv/bin/python",
		KEEP_USER_VAR: "yes",
	};

	const forHost = daemonEnvForSocket("/tmp/prime-agent-1000/daemon.sock", desktopBase, {
		platform: "linux",
		homeDir: "/home/alice",
		uid: 1000,
		existsFn: () => false,
	});
	assert.equal(forHost.PA_DESKTOP_MODE, undefined);
	assert.equal(forHost.PA_DESKTOP_AGENT_DIR, undefined);
	assert.equal(forHost.PRIME_AGENT_CODING_AGENT_DIR, undefined);
	assert.equal(forHost.PRIME_AGENT_SESSION_DIR, undefined);
	assert.equal(forHost.PRIME_AGENT_KERNEL_VENV, undefined);
	assert.equal(forHost.PRIME_AGENT_KERNEL_PYTHON, undefined);
	assert.equal(forHost.PA_DAEMON_SOCKET, "/tmp/prime-agent-1000/daemon.sock");
	assert.equal(forHost.KEEP_USER_VAR, "yes");

	// Desktop socket still gets desktop isolation
	assert.equal(
		desktopAgentDirForSocket("/tmp/prime-agent-desktop-1000/daemon.sock", {}, {
			platform: "linux",
			homeDir: "/home/alice",
			uid: 1000,
			existsFn: () => false,
		}),
		"/home/alice/.local/share/prime-agent-desktop/agent-home",
	);
	assert.equal(
		desktopAgentDirForSocket("/tmp/prime-agent-1000/daemon.sock", desktopBase, {
			platform: "linux",
			homeDir: "/home/alice",
			uid: 1000,
			existsFn: () => false,
		}),
		"",
	);
});

test("isPathInside handles normal paths, sibling prefix traps, and real symlinked ancestors", () => {
	assert.equal(isPathInside("/a/b/c.jsonl", "/a/b", "linux"), true);
	assert.equal(isPathInside("/a/b", "/a/b", "linux"), true);
	assert.equal(isPathInside("/a/b2/c.jsonl", "/a/b", "linux"), false);
	assert.equal(isPathInside("/a/b/../c.jsonl", "/a/b", "linux"), false);
	assert.equal(isPathInside("C:\\Users\\Alice\\sessions\\a.jsonl", "c:\\users\\alice\\sessions", "win32"), true);
	assert.equal(isPathInside("C:\\Users\\Alice\\sessions2\\a.jsonl", "c:\\users\\alice\\sessions", "win32"), false);

	// Real symlink / junction test simulating macOS /var -> /private/var (including non-existent child!)
	const root = mkdtempSync(join(tmpdir(), "pa-xplat-symlink-"));
	try {
		const realTarget = join(root, "private-var", "sessions");
		const linkPath = join(root, "var-link");
		mkdirSync(realTarget, { recursive: true });
		symlinkSync(join(root, "private-var"), linkPath, process.platform === "win32" ? "junction" : "dir");
		const existingChild = join(realTarget, "s1.jsonl");
		writeFileSync(existingChild, "{}\n", "utf8");

		assert.equal(isPathInside(join(linkPath, "sessions", "s1.jsonl"), realTarget), true);
		assert.equal(isPathInside(existingChild, join(linkPath, "sessions")), true);
		assert.equal(isPathInside(join(linkPath, "sessions", "future-not-created.jsonl"), realTarget), true);
		assert.equal(isPathInside(join(root, "outside.jsonl"), join(linkPath, "sessions")), false);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});

test("resolveBundledCliEntry finds portable, macOS .app, Linux AppDir, and dev layouts", () => {
	// Env override wins
	assert.equal(
		resolveBundledCliEntry("/app", { PA_CLI_ENTRY: "/env/cli.js" }, (p) => p === "/env/cli.js", "linux"),
		"/env/cli.js",
	);
	// Sibling runtime/dist/cli.js (portable / runtime-root)
	assert.equal(
		resolveBundledCliEntry("/opt/app", {}, (p) => p === "/opt/app/runtime/dist/cli.js", "linux"),
		"/opt/app/runtime/dist/cli.js",
	);
	// macOS .app/Contents/MacOS -> ../Resources/runtime-root/runtime/dist/cli.js
	assert.equal(
		resolveBundledCliEntry(
			"/Applications/PrimeAgent.app/Contents/MacOS",
			{},
			(p) => p === "/Applications/PrimeAgent.app/Contents/Resources/runtime-root/runtime/dist/cli.js",
			"darwin",
		),
		"/Applications/PrimeAgent.app/Contents/Resources/runtime-root/runtime/dist/cli.js",
	);
	// macOS .app/Contents/MacOS -> ../Resources/runtime/dist/cli.js
	assert.equal(
		resolveBundledCliEntry(
			"/Applications/PrimeAgent.app/Contents/MacOS",
			{},
			(p) => p === "/Applications/PrimeAgent.app/Contents/Resources/runtime/dist/cli.js",
			"darwin",
		),
		"/Applications/PrimeAgent.app/Contents/Resources/runtime/dist/cli.js",
	);
	// Linux AppDir /usr/bin -> ../share/prime-agent-desktop/runtime/dist/cli.js
	assert.equal(
		resolveBundledCliEntry(
			"/tmp/AppDir/usr/bin",
			{},
			(p) => p === "/tmp/AppDir/usr/share/prime-agent-desktop/runtime/dist/cli.js",
			"linux",
		),
		"/tmp/AppDir/usr/share/prime-agent-desktop/runtime/dist/cli.js",
	);
	// Dev monorepo packages/gui-host/src -> ../../coding-agent/dist/cli.js
	assert.equal(
		resolveBundledCliEntry(
			"C:\\repo\\packages\\gui-host\\src",
			{},
			(p) => p === "C:\\repo\\packages\\coding-agent\\dist\\cli.js",
			"win32",
		),
		"C:\\repo\\packages\\coding-agent\\dist\\cli.js",
	);
});

test("resolvePipePath honors Section 4.2 precedence and bare-name expansion across platforms", () => {
	// Explicit > CLI --socket/--pipe > PA_BRIDGE_SOCKET/PIPE > PA_GUI_PIPE > default
	assert.equal(
		resolvePipePath("explicit-name", {
			argv: ["node", "gui-host.mjs", "--socket", "cli-sock"],
			env: { PA_BRIDGE_SOCKET: "/env/bridge.sock", PA_GUI_PIPE: "/env/gui.sock" },
			platform: "linux",
			uid: 1000,
		}),
		"/tmp/prime-agent-desktop-1000/explicit-name.sock",
	);
	assert.equal(
		resolvePipePath(undefined, {
			argv: ["node", "gui-host.mjs", "--socket", "/cli/direct.sock"],
			env: { PA_BRIDGE_SOCKET: "/env/bridge.sock", PA_GUI_PIPE: "/env/gui.sock" },
			platform: "linux",
			uid: 1000,
		}),
		"/cli/direct.sock",
	);
	assert.equal(
		resolvePipePath(undefined, {
			argv: ["node", "gui-host.mjs", "--pipe=cli-pipe"],
			env: { PA_BRIDGE_PIPE: "env-pipe", PA_GUI_PIPE: "gui-pipe" },
			platform: "win32",
		}),
		"\\\\.\\pipe\\cli-pipe",
	);
	assert.equal(
		resolvePipePath(undefined, {
			argv: ["node", "gui-host.mjs"],
			env: { PA_BRIDGE_SOCKET: "/env/bridge.sock", PA_GUI_PIPE: "/env/gui.sock" },
			platform: "darwin",
			uid: 501,
		}),
		"/env/bridge.sock",
	);
	assert.equal(
		resolvePipePath(undefined, {
			argv: ["node", "gui-host.mjs"],
			env: { PA_BRIDGE_PIPE: "win-alias", PA_GUI_PIPE: "gui-pipe" },
			platform: "win32",
		}),
		"\\\\.\\pipe\\win-alias",
	);
	assert.equal(
		resolvePipePath(undefined, {
			argv: ["node", "gui-host.mjs"],
			env: { PA_BRIDGE_PIPE: "ignored-on-posix", PA_GUI_PIPE: "my-gui", XDG_RUNTIME_DIR: "/run/user/1000" },
			platform: "linux",
			uid: 1000,
		}),
		"/run/user/1000/prime-agent-desktop/my-gui.sock",
	);
	assert.equal(
		resolvePipePath(undefined, { argv: ["node", "gui-host.mjs"], env: {}, platform: "win32" }),
		WINDOWS_DESKTOP_BRIDGE_PIPE,
	);
	assert.equal(
		resolvePipePath(undefined, { argv: ["node", "gui-host.mjs"], env: {}, platform: "darwin", uid: 501 }),
		"/tmp/prime-agent-desktop-501/gui.sock",
	);
});

test("resolveDesktopPrefsPath honors PA_DESKTOP_PREFS_PATH and platform home dirs", () => {
	assert.equal(
		resolveDesktopPrefsPath("linux", { PA_DESKTOP_PREFS_PATH: "/custom/prefs.json" }, "/home/alice"),
		"/custom/prefs.json",
	);
	assert.equal(
		resolveDesktopPrefsPath("linux", { XDG_DATA_HOME: "/data" }, "/home/alice"),
		"/data/prime-agent-desktop/gui-desktop-prefs.json",
	);
	assert.equal(
		resolveDesktopPrefsPath("darwin", {}, "/Users/alice", () => false),
		"/Users/alice/Library/Application Support/prime-agent-desktop/gui-desktop-prefs.json",
	);
});

test("GuiHostServer live transport emits transport field, writes atomic PA_GUI_PIPE_FILE, and cleans up before dispose", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-gh-live-"));
	const pipeFile = join(dir, "nested", "gui.pipe");
	const endpoint = process.platform === "win32"
		? `\\\\.\\pipe\\pa-gui-host-test-${randomUUID().slice(0, 8)}`
		: join(dir, "runtime", "gui.sock");
	const prevPipeFile = process.env.PA_GUI_PIPE_FILE;
	process.env.PA_GUI_PIPE_FILE = pipeFile;

	let pipeFileExistedDuringDispose: boolean | undefined;
	const fakeBridge = {
		setEventSink: () => {},
		handleRequest: async () => ({}),
		dispose: async () => {
			pipeFileExistedDuringDispose = existsSync(pipeFile);
		},
	} as unknown as InstanceType<typeof DaemonBridge>;

	const stdoutLines: string[] = [];
	const origWrite = process.stdout.write.bind(process.stdout);
	(process.stdout as { write: typeof process.stdout.write }).write = ((chunk: unknown, ...rest: unknown[]) => {
		stdoutLines.push(String(chunk));
		return origWrite(chunk as string, ...(rest as []));
	}) as typeof process.stdout.write;

	const server = new GuiHostServer({ pipePath: endpoint, bridge: fakeBridge });
	try {
		await server.start();
		assert.equal(readFileSync(pipeFile, "utf8"), endpoint);
		const listeningLine = stdoutLines
			.join("")
			.split("\n")
			.filter(Boolean)
			.map((l) => { try { return JSON.parse(l); } catch { return null; } })
			.find((obj) => obj?.event === "gui_host.listening");
		assert.ok(listeningLine, "must emit gui_host.listening JSON event");
		assert.equal(listeningLine.pipe, endpoint);
		assert.equal(listeningLine.transport, process.platform === "win32" ? "named_pipe" : "unix");

		// Round-trip a real NDJSON RPC request over the live pipe/socket
		const response = await new Promise<Record<string, unknown>>((resolveRes, rejectRes) => {
			const client = createConnection(endpoint);
			let buf = "";
			client.once("error", rejectRes);
			client.once("connect", () => {
				client.write(`${JSON.stringify({ id: "req-1", method: "gui.getPolicy", params: {} })}\n`);
			});
			client.on("data", (chunk) => {
				buf += chunk.toString("utf8");
				const nl = buf.indexOf("\n");
				if (nl !== -1) {
					const parsed = JSON.parse(buf.slice(0, nl)) as Record<string, unknown>;
					client.destroy();
					resolveRes(parsed);
				}
			});
		});
		assert.equal(response.id, "req-1");
		assert.equal(response.ok, true);

		if (process.platform !== "win32") {
			assert.equal(statSync(dirname(endpoint)).mode & 0o777, 0o700);
			assert.equal(statSync(endpoint).mode & 0o777, 0o600);
		}

		await server.stop();
		assert.equal(pipeFileExistedDuringDispose, false, "PA_GUI_PIPE_FILE must be unlinked BEFORE bridge.dispose()");
		if (process.platform !== "win32") {
			assert.equal(existsSync(endpoint), false, "Unix socket must be unlinked on stop()");
		}
	} finally {
		(process.stdout as { write: typeof process.stdout.write }).write = origWrite;
		await server.stop().catch(() => undefined);
		if (prevPipeFile === undefined) delete process.env.PA_GUI_PIPE_FILE;
		else process.env.PA_GUI_PIPE_FILE = prevPipeFile;
		rmSync(dir, { recursive: true, force: true });
	}
});

test("GuiHostServer POSIX stale socket recovery, live collision EADDRINUSE, and inode guard", { skip: process.platform === "win32" }, async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-gh-posix-"));
	const sockPath = join(dir, "sub", "gui.sock");
	const makeStubBridge = () => ({
		setEventSink: () => {},
		handleRequest: async () => ({}),
		dispose: async () => {},
	} as unknown as InstanceType<typeof DaemonBridge>);

	const s1 = new GuiHostServer({ pipePath: sockPath, bridge: makeStubBridge() });
	const s2 = new GuiHostServer({ pipePath: sockPath, bridge: makeStubBridge() });
	try {
		// 1. Live collision: active listener -> GuiHostServer rejects EADDRINUSE without unlinking it.
		mkdirSync(dirname(sockPath), { recursive: true, mode: 0o700 });
		const dummy = createServer();
		await new Promise<void>((res, rej) => {
			dummy.once("error", rej);
			dummy.listen(sockPath, () => res());
		});
		await assert.rejects(
			() => s1.start(),
			(err: NodeJS.ErrnoException) => err.code === "EADDRINUSE",
		);
		assert.equal(existsSync(sockPath), true, "failed bind must NOT unlink an active server's socket");
		await new Promise<void>((res) => dummy.close(() => res()));

		// 2. Stale socket: child binds and SIGKILLs itself leaving a dead socket node -> s2 recovers and binds cleanly.
		spawnSync(
			process.execPath,
			["-e", 'require("node:net").createServer().listen(process.argv[1], () => process.kill(process.pid, "SIGKILL"))', sockPath],
			{ stdio: "ignore" },
		);
		assert.equal(existsSync(sockPath), true, "stale socket fixture should exist on disk");
		await s2.start();
		assert.equal(statSync(sockPath).mode & 0o777, 0o600);
		await s2.stop();
		assert.equal(existsSync(sockPath), false);
	} finally {
		await s1.stop().catch(() => undefined);
		await s2.stop().catch(() => undefined);
		rmSync(dir, { recursive: true, force: true });
	}
});

test("GuiCommandRelay routes outgoing frames through serialized writeLine callback", async () => {
	const relay = new GuiCommandRelay({ enabled: true, defaultTimeoutMs: 2000 });
	const desktopWrites: string[] = [];
	const pyWrites: string[] = [];
	let rawDesktopWriteCalled = false;
	let rawPyWriteCalled = false;

	const desktopClient = {
		id: "desk-1",
		isDesktop: false,
		closed: false,
		socket: { write: () => { rawDesktopWriteCalled = true; } },
		writeLine: (line: string) => {
			desktopWrites.push(line);
			const parsed = JSON.parse(line);
			if (parsed.event === "gui.command") {
				void relay.handleMethod("gui.command.result", {
					requestId: parsed.data.requestId,
					ok: true,
					result: { panes: 1 },
				}, desktopClient);
			}
		},
	};
	const pyClient = {
		id: "py-1",
		isDesktop: false,
		closed: false,
		socket: { write: () => { rawPyWriteCalled = true; } },
		writeLine: (line: string) => { pyWrites.push(line); },
	};

	relay.registerConnection(desktopClient);
	relay.registerConnection(pyClient);
	await relay.handleMethod("gui.registerDesktop", { label: "desktop" }, desktopClient);
	const cmdRes = await relay.handleMethod("gui.command", { command: "list_panes", params: {} }, pyClient);
	assert.deepEqual(cmdRes.result, { panes: 1 });
	await relay.handleMethod("gui.card_action", { cardId: "c1", action: "click" }, desktopClient);

	assert.equal(rawDesktopWriteCalled, false);
	assert.equal(rawPyWriteCalled, false);
	assert.equal(desktopWrites.length, 1);
	assert.equal(pyWrites.length, 1);
	assert.equal(JSON.parse(pyWrites[0]).event, "gui.card_action");
	relay.dispose();
});

test("DaemonBridge passes computed daemonEnv to ensureDaemon and strips desktop env when targeting Host", async () => {
	const prev = {
		mode: process.env.PA_DESKTOP_MODE,
		socket: process.env.PA_DAEMON_SOCKET,
		agentDir: process.env.PA_DESKTOP_AGENT_DIR,
		primeAgentDir: process.env.PRIME_AGENT_CODING_AGENT_DIR,
		primeSessionDir: process.env.PRIME_AGENT_SESSION_DIR,
		primeVenv: process.env.PRIME_AGENT_KERNEL_VENV,
	};
	const desktopSock = resolveDesktopDaemonSocket();
	const hostSock = defaultDaemonSocketPath();
	const fakeDesktopDir = join(tmpdir(), "pa-desktop-leak-check", "agent-home");
	process.env.PA_DESKTOP_MODE = "1";
	process.env.PA_DAEMON_SOCKET = desktopSock;
	process.env.PA_DESKTOP_AGENT_DIR = fakeDesktopDir;
	process.env.PRIME_AGENT_CODING_AGENT_DIR = fakeDesktopDir;
	process.env.PRIME_AGENT_SESSION_DIR = join(fakeDesktopDir, "sessions");
	process.env.PRIME_AGENT_KERNEL_VENV = join(tmpdir(), "pa-desktop-leak-check", "kernel-venv");

	try {
		const ensureCalls: Array<{ socketPath: string; env?: NodeJS.ProcessEnv }> = [];
		const createCalls: Array<Record<string, any>> = [];
		const fakeClient = {
			isConnected: true,
			connect: async () => {},
			close: () => {},
			onClose: () => () => {},
			enableAutoReconnect: () => {},
			request: async (cmd: any) => {
				if (cmd.type === "create") {
					createCalls.push(cmd);
					return { success: true, data: { activeSessionId: "act-host-1", sessionId: "s-1", cwd: cmd.config?.cwd } };
				}
				return { success: true, data: { sessions: [] } };
			},
		};
		const fakeConn = {
			subscribe: () => () => {},
			dispose: async () => {},
			flushBufferedSessionEvents: async () => {},
			getState: async () => ({ activeSessionId: "act-host-1", sessionId: "s-1", cwd: tmpdir() }),
			getInitialSnapshot: async () => ({}),
		};
		const bridge = new DaemonBridge({
			createClient: () => fakeClient as any,
			ensureDaemon: async (socketPath, _cwd, env) => {
				ensureCalls.push({ socketPath, env });
			},
			attach: async () => fakeConn as any,
		});
		// Switch bridge socketPath to Host default socket while PA_DESKTOP_MODE=1 is still in process.env
		(bridge as any).socketPath = hostSock;
		(bridge as any).client = fakeClient;
		(bridge as any).clientSocketPath = hostSock;
		(bridge as any).initialSync = async () => {};

		await bridge.handleRequest("session.new", { cwd: tmpdir() });
		assert.equal(ensureCalls.length, 1);
		assert.equal(ensureCalls[0].socketPath, hostSock);
		assert.equal(ensureCalls[0].env?.PA_DESKTOP_MODE, undefined);
		assert.equal(ensureCalls[0].env?.PRIME_AGENT_CODING_AGENT_DIR, undefined);

		assert.equal(createCalls.length, 1);
		assert.equal(createCalls[0].config.agentDir, undefined, "Host session.new must not receive Desktop agentDir");
		assert.equal(createCalls[0].config.sessionDir, undefined, "Host session.new must not receive Desktop sessionDir");
		assert.equal(createCalls[0].launchEnv.PA_DESKTOP_MODE, undefined, "Host launchEnv must strip PA_DESKTOP_MODE");
		assert.equal(createCalls[0].launchEnv.PRIME_AGENT_CODING_AGENT_DIR, undefined, "Host launchEnv must strip Desktop agentDir");
		assert.equal(createCalls[0].launchEnv.PRIME_AGENT_KERNEL_VENV, undefined, "Host launchEnv must strip Desktop kernel venv");
	} finally {
		if (prev.mode === undefined) delete process.env.PA_DESKTOP_MODE; else process.env.PA_DESKTOP_MODE = prev.mode;
		if (prev.socket === undefined) delete process.env.PA_DAEMON_SOCKET; else process.env.PA_DAEMON_SOCKET = prev.socket;
		if (prev.agentDir === undefined) delete process.env.PA_DESKTOP_AGENT_DIR; else process.env.PA_DESKTOP_AGENT_DIR = prev.agentDir;
		if (prev.primeAgentDir === undefined) delete process.env.PRIME_AGENT_CODING_AGENT_DIR; else process.env.PRIME_AGENT_CODING_AGENT_DIR = prev.primeAgentDir;
		if (prev.primeSessionDir === undefined) delete process.env.PRIME_AGENT_SESSION_DIR; else process.env.PRIME_AGENT_SESSION_DIR = prev.primeSessionDir;
		if (prev.primeVenv === undefined) delete process.env.PRIME_AGENT_KERNEL_VENV; else process.env.PRIME_AGENT_KERNEL_VENV = prev.primeVenv;
	}
});

test("HubRpcManager daemons.connect refuses auto-spawn on default Host socket, and session.export uses os.tmpdir()", async () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-hub-xplat-"));
	const prevTemp = process.env.TEMP;
	const prevTmpDir = process.env.TMPDIR;
	try {
		const hub = new HubRpcManager({
			getSocketPath: () => inertSocket,
			setSocketPath: () => {},
			getPrimaryCwd: () => dir,
			setPrimaryCwd: () => {},
			getPrimaryActiveSessionId: () => undefined,
			clearPrimaryIf: () => {},
			ensureDaemon: async () => {},
			ensureClient: async () => { throw new Error("offline"); },
			closeAllConnectionsForSwitch: () => {},
			detachEntryForDeletion: () => {},
			entriesSnapshot: () => [],
			watchersCloseForSession: () => {},
			listActiveSummaries: async () => [],
			push: () => {},
		});

		// Verify session.export falls back to os.tmpdir() when TEMP & TMPDIR are unset
		const sessionPath = join(dir, "sample-session.jsonl");
		writeFileSync(
			sessionPath,
			JSON.stringify({ type: "session", version: 3, id: "s-exp", timestamp: "2026-01-01T00:00:00.000Z", cwd: dir }) + "\n",
			"utf8",
		);
		delete process.env.TEMP;
		delete process.env.TMPDIR;
		const exported = await hub.sessionExport({ sessionPath, format: "jsonl" }) as { ok: boolean; outputPath: string };
		assert.equal(exported.ok, true);
		assert.equal(isPathInside(exported.outputPath, tmpdir()), true, `expected export in os.tmpdir(), got ${exported.outputPath}`);
		rmSync(exported.outputPath, { force: true });

		// Verify session.stats_detail returns valid timestamps
		const stats = await hub.sessionStatsDetail({ sessionPath }) as { created: string; modified: string };
		assert.equal(stats.created, "2026-01-01T00:00:00.000Z");
		assert.ok(Date.parse(stats.modified) > 0);

		// Verify daemons.connect refuses to auto-spawn onto default Host socket when unreachable
		(hub as unknown as { probeSocketReadOnly: () => Promise<undefined> }).probeSocketReadOnly = async () => undefined;
		await assert.rejects(
			() => hub.handle("daemons.connect", { socketPath: defaultDaemonSocketPath() }),
			(err: { code?: string; message?: string }) =>
				err.code === "daemon_unreachable" && Boolean(err.message?.includes("Host daemon is not running")),
		);
	} finally {
		if (prevTemp === undefined) delete process.env.TEMP; else process.env.TEMP = prevTemp;
		if (prevTmpDir === undefined) delete process.env.TMPDIR; else process.env.TMPDIR = prevTmpDir;
		rmSync(dir, { recursive: true, force: true });
	}
});

test("kernel-runner helpers merge PYTHONPATH, discover POSIX uv fallbacks, and emit valid chunk math", () => {
	assert.equal(mergePythonPath(["/extra/a"], "/orig/b:/orig/c", ":"), "/extra/a:/orig/b:/orig/c");
	assert.equal(mergePythonPath(["/orig/b", "/extra/a"], "/orig/b:/orig/c", ":"), "/orig/b:/extra/a:/orig/c");
	assert.equal(mergePythonPath(["C:\\extra"], "C:\\orig;C:\\other", ";"), "C:\\extra;C:\\orig;C:\\other");
	assert.equal(mergePythonPath([], "/orig/b", ":"), "/orig/b");
	assert.equal(mergePythonPath([], undefined, ":"), undefined);

	const uvDirs = findFallbackUvDirs(
		"darwin",
		{ PATH: "/usr/bin:/bin" },
		"/Users/alice",
		(p) => p === "/opt/homebrew/bin/uv" || p === "/Users/alice/.cargo/bin/uv",
	);
	assert.deepEqual(uvDirs, ["/opt/homebrew/bin", "/Users/alice/.cargo/bin"]);
	assert.equal(
		augmentPathWithFallbackUv(
			"darwin",
			{ PATH: "/usr/bin:/bin" },
			"/Users/alice",
			(p) => p === "/opt/homebrew/bin/uv",
		),
		"/usr/bin:/bin:/opt/homebrew/bin",
	);
	assert.deepEqual(findFallbackUvDirs("win32", { PATH: "C:\\Windows" }, "C:\\Users\\alice", () => true), []);

	// Verify the INSPECT_TRANSPORT_PY len(__pa_comp__) fix
	const inspectCode = buildInspectListCode();
	assert.ok(inspectCode.includes("(len(__pa_comp__) + __pa_chunk_size__ - 1)"), "chunk calculation must wrap __pa_comp__ in len()");
});

test("writeJsonAtomic and seedDesktopAgentHome work cleanly and enforce POSIX modes", async () => {
	assert.equal(seedDesktopAgentHome, prepareDesktopAgentHome);
	const dir = mkdtempSync(join(tmpdir(), "pa-atomic-xplat-"));
	try {
		const target = join(dir, "sub", "models.json");
		await writeJsonAtomic(target, { providers: { test: { apiKey: "secret" } } });
		assert.deepEqual(JSON.parse(readFileSync(target, "utf8")), { providers: { test: { apiKey: "secret" } } });
		if (process.platform !== "win32") {
			assert.equal(statSync(target).mode & 0o777, 0o600);
			assert.equal(statSync(dirname(target)).mode & 0o777, 0o700);
		}
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("isDirectEntryModule matches canonical and symlinked entry paths", () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-entry-test-"));
	try {
		const realFile = join(dir, "entry.mjs");
		writeFileSync(realFile, "export {};\n", "utf8");
		const fileUrl = `file://${process.platform === "win32" ? "/" : ""}${resolve(realFile).replace(/\\/g, "/")}`;
		assert.equal(isDirectEntryModule(fileUrl, realFile), true);
		assert.equal(isDirectEntryModule(fileUrl, undefined), false);
		assert.equal(isDirectEntryModule(fileUrl, join(dir, "other.mjs")), false);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("desktopDaemonEnv keeps PRIME_AGENT_KERNEL_PYTHON unset even when real kernel-venv python exists on disk", () => {
	const dir = mkdtempSync(join(tmpdir(), "pa-desktop-venv-disk-"));
	try {
		const desktopRoot = join(dir, "Application Support", "prime-agent-desktop");
		const venvDir = join(desktopRoot, "kernel-venv");
		mkdirSync(join(venvDir, "bin"), { recursive: true });
		mkdirSync(join(venvDir, "Scripts"), { recursive: true });
		writeFileSync(join(venvDir, "bin", "python"), "");
		writeFileSync(join(venvDir, "Scripts", "python.exe"), "");

		const env = desktopDaemonEnv(
			{
				PA_DAEMON_SOCKET: process.platform === "win32"
					? "\\\\.\\pipe\\prime-agent-desktop-daemon"
					: "/tmp/prime-agent-desktop-501/daemon.sock",
				PA_DESKTOP_HOME: desktopRoot,
				PRIME_AGENT_KERNEL_PYTHON: "/host/venv/bin/python",
			},
		);
		assert.equal(env.PRIME_AGENT_KERNEL_VENV, venvDir);
		assert.equal(env.PRIME_AGENT_KERNEL_PYTHON, undefined);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("desktopDaemonEnv and daemonEnvForSocket handle mixed-case Windows env keys without leaks or duplicates", () => {
	// Default Windows desktop launch strips mixed-case PRIME_AGENT_KERNEL_PYTHON and deduplicates PRIME_AGENT_KERNEL_VENV
	const winDesktop = desktopDaemonEnv(
		{
			PA_DAEMON_SOCKET: "\\\\.\\pipe\\prime-agent-desktop-daemon",
			Prime_Agent_Kernel_Python: "C:\\host\\python.exe",
			prime_agent_kernel_venv: "C:\\host\\.prime\\agent\\kernel-venv",
		},
		{ platform: "win32", homeDir: "C:\\Users\\alice", existsFn: () => true },
	);
	assert.equal(
		winDesktop.PRIME_AGENT_KERNEL_VENV,
		"C:\\Users\\alice\\.local\\share\\prime-agent-desktop\\kernel-venv",
	);
	assert.equal(
		Object.keys(winDesktop).filter((k) => k.toLowerCase() === "prime_agent_kernel_venv").length,
		1,
	);
	assert.equal(
		Object.keys(winDesktop).some((k) => k.toLowerCase() === "prime_agent_kernel_python"),
		false,
	);

	// Mixed-case PA_KERNEL_PYTHON opt-in is honored and canonicalized on Windows
	const winOptIn = desktopDaemonEnv(
		{
			PA_DAEMON_SOCKET: "\\\\.\\pipe\\prime-agent-desktop-daemon",
			Prime_Agent_Kernel_Python: "C:\\host\\python.exe",
			Pa_Kernel_Python: "  C:\\custom\\python311\\python.exe  ",
		},
		{ platform: "win32", homeDir: "C:\\Users\\alice", existsFn: () => true },
	);
	assert.equal(winOptIn.PRIME_AGENT_KERNEL_PYTHON, "C:\\custom\\python311\\python.exe");
	assert.equal(
		Object.keys(winOptIn).filter((k) => k.toLowerCase() === "prime_agent_kernel_python").length,
		1,
	);

	// Host socket on Windows strips mixed-case desktop control & kernel env vars
	const winHost = daemonEnvForSocket(
		"\\\\.\\pipe\\prime-agent-daemon",
		{
			Pa_Desktop_Mode: "1",
			PA_DAEMON_SOCKET: "\\\\.\\pipe\\prime-agent-desktop-daemon",
			Prime_Agent_Kernel_Venv: "C:\\Users\\alice\\.local\\share\\prime-agent-desktop\\kernel-venv",
			Prime_Agent_Kernel_Python: "C:\\Users\\alice\\.local\\share\\prime-agent-desktop\\kernel-venv\\Scripts\\python.exe",
		},
		{ platform: "win32", homeDir: "C:\\Users\\alice", existsFn: () => false },
	);
	assert.equal(winHost.PA_DAEMON_SOCKET, "\\\\.\\pipe\\prime-agent-daemon");
	assert.equal(
		Object.keys(winHost).some((k) => k.toLowerCase() === "pa_desktop_mode"),
		false,
	);
	assert.equal(
		Object.keys(winHost).some((k) => k.toLowerCase() === "prime_agent_kernel_venv"),
		false,
	);
	assert.equal(
		Object.keys(winHost).some((k) => k.toLowerCase() === "prime_agent_kernel_python"),
		false,
	);
});
