import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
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

	it("createCliSubprocessLaunchSpec resolves a stale Cellar path on disk to the live prefix binary", () => {
		const root = mkdtempSync(join(tmpdir(), "pi-subprocess-launch-"));
		tempDirs.push(root);
		const staleExec = join(root, "Cellar", "node", "26.13.0_2", "bin", "node");
		const liveOptDir = join(root, "opt", "node", "bin");
		mkdirSync(liveOptDir, { recursive: true });
		const liveExec = join(liveOptDir, "node");
		writeFileSync(liveExec, "");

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
	});
});
