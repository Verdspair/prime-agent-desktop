import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { createCliSubprocessLaunchSpec, resolveSubprocessExecutable } from "../src/cli/subprocess-launch.js";

describe("resolveSubprocessExecutable", () => {
	const tempDirs: string[] = [];

	afterEach(() => {
		while (tempDirs.length > 0) {
			rmSync(tempDirs.pop()!, { recursive: true, force: true });
		}
	});

	it("returns the original executable unchanged when it still exists", () => {
		const orig = "/opt/homebrew/Cellar/node/26.13.0_2/bin/node";
		const resolved = resolveSubprocessExecutable(orig, {
			exists: (p) => p === orig || p === "/opt/homebrew/opt/node/bin/node",
			platform: "darwin",
			isBun: false,
		});
		expect(resolved).toBe(orig);
	});

	it("recovers from a deleted Homebrew Cellar realpath to the stable opt/bin symlink even with minimal Finder PATH", () => {
		const stale = "/opt/homebrew/Cellar/node/26.13.0_2/bin/node";
		const optBin = "/opt/homebrew/opt/node/bin/node";
		const resolved = resolveSubprocessExecutable(stale, {
			env: { PATH: "/usr/bin:/bin:/usr/sbin:/sbin" },
			exists: (p) => p === optBin,
			platform: "darwin",
			isBun: false,
		});
		expect(resolved).toBe(optBin);

		const prefixBin = "/opt/homebrew/bin/node";
		const resolvedPrefix = resolveSubprocessExecutable(stale, {
			env: { PATH: "/usr/bin:/bin" },
			exists: (p) => p === prefixBin,
			platform: "darwin",
			isBun: false,
		});
		expect(resolvedPrefix).toBe(prefixBin);
	});

	it("recovers versioned Homebrew formulas such as node@22 to matching opt prefix", () => {
		const stale = "/usr/local/Cellar/node@22/22.11.0/bin/node";
		const optBin = "/usr/local/opt/node@22/bin/node";
		const resolved = resolveSubprocessExecutable(stale, {
			env: { PATH: "/usr/bin:/bin" },
			exists: (p) => p === optBin,
			platform: "darwin",
			isBun: false,
		});
		expect(resolved).toBe(optBin);
	});

	it("recovers from a deleted version-manager path via PATH on POSIX and Windows", () => {
		const stalePosix = "/Users/dev/.nvm/versions/node/v22.10.0/bin/node";
		const livePosix = "/Users/dev/.nvm/versions/node/v22.14.0/bin/node";
		expect(
			resolveSubprocessExecutable(stalePosix, {
				env: { PATH: `/Users/dev/.nvm/versions/node/v22.14.0/bin:/usr/bin` },
				exists: (p) => p === livePosix,
				platform: "linux",
				isBun: false,
			}),
		).toBe(livePosix);

		const staleWin = "C:\\nvm\\v22.10.0\\node.exe";
		const liveWin = "C:\\Program Files\\nodejs\\node.exe";
		expect(
			resolveSubprocessExecutable(staleWin, {
				env: { Path: "C:\\Windows\\System32;C:\\Program Files\\nodejs" },
				exists: (p) => p === liveWin,
				platform: "win32",
				isBun: false,
			}),
		).toBe(liveWin);
	});

	it("falls back to standard POSIX bin dirs when PATH omits Homebrew", () => {
		const stale = "/custom/removed/node";
		const resolved = resolveSubprocessExecutable(stale, {
			env: { PATH: "/usr/bin:/bin" },
			exists: (p) => p === "/opt/homebrew/bin/node",
			platform: "darwin",
			isBun: false,
		});
		expect(resolved).toBe("/opt/homebrew/bin/node");
	});

	it("returns original executable when no live replacement exists", () => {
		const stale = "/nonexistent/node";
		expect(
			resolveSubprocessExecutable(stale, {
				env: { PATH: "/nonexistent/bin" },
				exists: () => false,
				platform: "darwin",
				isBun: false,
			}),
		).toBe(stale);
	});

	it("recovers a deleted Bun native release binary to its managed bin launcher even with minimal PATH", () => {
		const staleRelease =
			"/Users/dev/.local/share/prime-agent/releases/0.9.8-darwin-arm64-aaaaaaaaaaaaaaaa/prime-agent";
		const liveLauncher = "/Users/dev/.local/share/prime-agent/bin/prime-agent";
		const resolved = resolveSubprocessExecutable(staleRelease, {
			env: { PATH: "/usr/bin:/bin" },
			exists: (p) => p === liveLauncher,
			platform: "darwin",
			isBun: true,
		});
		expect(resolved).toBe(liveLauncher);
	});

	it("handles Windows PATH case variations, merged Path+PATH overrides, quoted entries, and extensionless node", () => {
		const staleWin = "C:\\nvm\\v22.10.0\\node.exe";
		const oldWin = "C:\\nvm\\v22.12.0\\node.exe";
		const freshWin = "C:\\Program Files\\nodejs\\node.exe";

		// Merged `{ ...process.env, ...launchEnv }` often has both `Path` and `PATH`; later key wins.
		expect(
			resolveSubprocessExecutable(staleWin, {
				env: {
					Path: "C:\\nvm\\v22.12.0",
					PATH: '"C:\\Program Files\\nodejs";C:\\Windows\\System32',
				},
				exists: (p) => p === oldWin || p === freshWin,
				platform: "win32",
				isBun: false,
			}),
		).toBe(freshWin);

		// Empty `Path` does not shadow non-empty `PATH`, and lowercase `path` works too.
		expect(
			resolveSubprocessExecutable(staleWin, {
				env: { Path: "", path: '"C:\\Program Files\\nodejs"' },
				exists: (p) => p === freshWin,
				platform: "win32",
				isBun: false,
			}),
		).toBe(freshWin);

		// Extensionless Windows executable resolves to `node.exe` and never picks `.cmd`/`.bat`.
		const probed: string[] = [];
		expect(
			resolveSubprocessExecutable("C:\\nvm\\v22.10.0\\node", {
				env: {
					Path: "C:\\Program Files\\nodejs",
					PATHEXT: ".CMD;.BAT;.EXE",
				},
				exists: (p) => {
					probed.push(p);
					return p === freshWin || p.endsWith(".cmd") || p.endsWith(".bat");
				},
				platform: "win32",
				isBun: false,
			}),
		).toBe(freshWin);
		expect(probed.some((p) => p.endsWith(".cmd") || p.endsWith(".bat"))).toBe(false);

		// Case-insensitive deduplication avoids re-probing the stale executable via different casing/slashes.
		const probedDedup: string[] = [];
		expect(
			resolveSubprocessExecutable("C:/NVM/V22.10.0/NODE.EXE", {
				env: { Path: "c:\\nvm\\v22.10.0;C:\\Program Files\\nodejs" },
				exists: (p) => {
					probedDedup.push(p);
					return p.toLowerCase() === freshWin.toLowerCase();
				},
				platform: "win32",
				isBun: false,
			}).toLowerCase(),
		).toBe(freshWin.toLowerCase());
		expect(probedDedup.filter((p) => p.toLowerCase().includes("v22.10.0"))).toHaveLength(1);
	});

	it("ignores relative PATH entries to avoid CWD binary hijacking", () => {
		const stalePosix = "/Users/dev/.nvm/versions/node/v22.10.0/bin/node";
		const livePosix = "/Users/dev/.nvm/versions/node/v22.14.0/bin/node";
		const probedPosix: string[] = [];
		expect(
			resolveSubprocessExecutable(stalePosix, {
				env: { PATH: ".:./bin:node_modules/.bin:/Users/dev/.nvm/versions/node/v22.14.0/bin" },
				exists: (p) => {
					probedPosix.push(p);
					return p === "node" || p === "bin/node" || p === "node_modules/.bin/node" || p === livePosix;
				},
				platform: "linux",
				isBun: false,
			}),
		).toBe(livePosix);
		expect(probedPosix).not.toContain("node");
		expect(probedPosix).not.toContain("bin/node");

		const staleWin = "C:\\nvm\\v22.10.0\\node.exe";
		const liveWin = "C:\\Program Files\\nodejs\\node.exe";
		const probedWin: string[] = [];
		expect(
			resolveSubprocessExecutable(staleWin, {
				env: { Path: ".;.\\bin;\\drive-relative;C:relative;C:\\Program Files\\nodejs" },
				exists: (p) => {
					probedWin.push(p);
					return p === liveWin || !p.startsWith("C:\\nvm");
				},
				platform: "win32",
				isBun: false,
			}),
		).toBe(liveWin);
		expect(probedWin).not.toContain("node.exe");
		expect(probedWin).not.toContain("bin\\node.exe");
		expect(probedWin).not.toContain("\\drive-relative\\node.exe");
	});

	it("skips directories (and non-executable files on POSIX) when probing disk", () => {
		const root = mkdtempSync(join(tmpdir(), "pi-subprocess-disk-"));
		tempDirs.push(root);
		const binName = process.platform === "win32" ? "node.exe" : "node";
		const dirShadow = join(root, "shadow");
		const nonExecDir = join(root, "nonexec");
		const liveDir = join(root, "live");
		mkdirSync(join(dirShadow, binName), { recursive: true });
		mkdirSync(nonExecDir, { recursive: true });
		mkdirSync(liveDir, { recursive: true });

		const nonExecFile = join(nonExecDir, binName);
		writeFileSync(nonExecFile, "");
		if (process.platform !== "win32") {
			chmodSync(nonExecFile, 0o644);
		}

		const liveFile = join(liveDir, binName);
		writeFileSync(liveFile, "");
		if (process.platform !== "win32") {
			chmodSync(liveFile, 0o755);
		}

		const delimiter = process.platform === "win32" ? ";" : ":";
		const pathEntries = process.platform === "win32" ? [dirShadow, liveDir] : [dirShadow, nonExecDir, liveDir];
		const staleExec = join(root, "missing", binName);
		const resolved = resolveSubprocessExecutable(staleExec, {
			env: { PATH: pathEntries.join(delimiter) },
			isBun: false,
		});
		expect(resolved).toBe(liveFile);
	});

	it("createCliSubprocessLaunchSpec forwards options.env and resolves a stale Cellar path on disk", () => {
		const root = mkdtempSync(join(tmpdir(), "pi-subprocess-launch-"));
		tempDirs.push(root);
		const staleExec = join(root, "Cellar", "node", "26.13.0_2", "bin", "node");
		const liveOptDir = join(root, "opt", "node", "bin");
		mkdirSync(liveOptDir, { recursive: true });
		const liveExec = join(liveOptDir, "node");
		writeFileSync(liveExec, "");
		if (process.platform !== "win32") {
			chmodSync(liveExec, 0o755);
		}

		const spec = createCliSubprocessLaunchSpec(
			["--mode", "daemon", "--daemon-socket", "/tmp/test.sock"],
			staleExec,
			["--enable-source-maps"],
			"/tmp/cli.js",
		);
		expect(spec.command).toBe(liveExec);
		expect(spec.args).toEqual([
			"--enable-source-maps",
			"/tmp/cli.js",
			"--mode",
			"daemon",
			"--daemon-socket",
			"/tmp/test.sock",
		]);

		const nvmStale = "/Users/dev/.nvm/versions/node/v22.10.0/bin/node";
		const nvmLive = "/Users/dev/.nvm/versions/node/v22.14.0/bin/node";
		const envSpec = createCliSubprocessLaunchSpec(["--mode", "daemon"], nvmStale, [], "/tmp/cli.js", {
			env: { PATH: "/Users/dev/.nvm/versions/node/v22.14.0/bin:/usr/bin" },
			exists: (p) => p === nvmLive,
			platform: "linux",
			isBun: false,
		});
		expect(envSpec.command).toBe(nvmLive);
	});
});
