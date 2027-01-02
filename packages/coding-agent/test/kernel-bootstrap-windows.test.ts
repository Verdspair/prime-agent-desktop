import type * as childProcess from "node:child_process";
import { createHash } from "node:crypto";
import { EventEmitter } from "node:events";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { PassThrough } from "node:stream";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
	buildBatchShimInvocation,
	DEFAULT_RLM_EXTRA_UV_ARGS,
	defaultUvCandidatePaths,
	ensureKernelPython,
	getKernelVenvDir,
	getUvInstallCommand,
	type KernelPythonSkill,
	kernelVenvPython,
	parsePathEntries,
	resolveRuntimeIdentity,
	windowsExecutableCandidates,
} from "../src/core/kernel/bootstrap.js";
import { ReplKernelManager } from "../src/core/kernel/repl-manager.js";

const { spawn } = vi.hoisted(() => ({ spawn: vi.fn<typeof childProcess.spawn>() }));
vi.mock("node:child_process", async (importOriginal) => ({
	...(await importOriginal<typeof childProcess>()),
	spawn,
}));

let tempDir = "";

beforeEach(() => {
	tempDir = mkdtempSync(join(tmpdir(), "prime-kernel-cmd-"));
});

afterEach(() => {
	rmSync(tempDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 });
});

describe("buildBatchShimInvocation", () => {
	it("keeps argument values out of the cmd.exe command string", () => {
		const invocation = buildBatchShimInvocation(
			"C:\\Tools & More\\uv.cmd",
			["with space", "%PATH%", "a&b", "pipe|value"],
			{ PATH: "original" },
			"testtoken",
		);
		expect(invocation.args).toEqual([
			"/d",
			"/v:off",
			"/s",
			"/c",
			'""%PRIME_AGENT_BATCH_testtoken_0%" "%PRIME_AGENT_BATCH_testtoken_1%" "%PRIME_AGENT_BATCH_testtoken_2%" "%PRIME_AGENT_BATCH_testtoken_3%" "%PRIME_AGENT_BATCH_testtoken_4%""',
		]);
		expect(invocation.args.join(" ")).not.toContain("Tools & More");
		expect(invocation.args.join(" ")).not.toContain("%PATH%");
		expect(invocation.env.PRIME_AGENT_BATCH_testtoken_0).toBe("C:\\Tools & More\\uv.cmd");
		expect(invocation.env.PRIME_AGENT_BATCH_testtoken_2).toBe("%PATH%");
	});

	it.each(['a"b', "line\nbreak", "line\rbreak", "null\0byte"])("rejects unsafe command or argument %j", (value) => {
		expect(() => buildBatchShimInvocation("uv.cmd", [value], {}, "testtoken")).toThrow(/cannot contain/);
		expect(() => buildBatchShimInvocation(value, [], {}, "testtoken")).toThrow(/cannot contain/);
	});

	it("rejects tokens that could alter the cmd.exe command string", () => {
		expect(() => buildBatchShimInvocation("uv.cmd", [], {}, "bad%PATH%")).toThrow(/unsupported characters/);
	});

	it("emits empty string arguments directly instead of empty env vars", () => {
		const invocation = buildBatchShimInvocation("uv.cmd", ["first", "", "third"], {}, "emptyarg");
		expect(invocation.args[4]).toBe(
			'""%PRIME_AGENT_BATCH_emptyarg_0%" "%PRIME_AGENT_BATCH_emptyarg_1%" "" "%PRIME_AGENT_BATCH_emptyarg_3%""',
		);
		expect(invocation.env.PRIME_AGENT_BATCH_emptyarg_2).toBeUndefined();
	});
});

describe("batch shim round-trip (Windows only)", () => {
	it.skipIf(process.platform !== "win32")(
		"passes metacharacter arguments exactly through cmd /s /c + .cmd shim",
		async () => {
			const shimDir = join(tempDir, "工具 & shims!");
			mkdirSync(shimDir, { recursive: true });
			const shimPath = join(shimDir, "capture.cmd");
			const captureJs = join(shimDir, "capture.cjs");
			const outPath = join(shimDir, "args.json");

			// Capture the arguments received by Node.
			writeFileSync(
				captureJs,
				[
					"// capture args as JSON",
					`require("fs").writeFileSync("${outPath.replace(/\\/g, "\\\\")}", JSON.stringify(process.argv.slice(2)) + "\\n", "utf8");`,
				].join("\n"),
				"utf8",
			);

			// .cmd shim that delegates to the capture script.
			// %* passes through the shell-split arguments as cmd.exe split them.
			writeFileSync(shimPath, `@echo off\r\n"${process.execPath}" "%~dp0capture.cjs" %*\r\n`, "utf8");

			const testArgs = [
				"simple",
				"with space",
				"%PATH%",
				"100%",
				"bang!",
				"caret^here",
				"ampers&nd",
				"pipe|char",
				"less<than",
				"greater>than",
				"",
				"工具",
				"(parens)",
				")closeParen(",
			];
			const invocation = buildBatchShimInvocation(shimPath, testArgs, process.env, "roundtrip");
			const comSpec = process.env.ComSpec ?? "cmd.exe";

			const { spawn: realSpawn } = await vi.importActual<typeof childProcess>("node:child_process");
			await new Promise<void>((resolve, reject) => {
				const child = realSpawn(comSpec, invocation.args, {
					env: invocation.env,
					stdio: "ignore",
					windowsVerbatimArguments: true,
				});
				child.on("error", reject);
				child.on("exit", (code) => {
					if (code === 0) resolve();
					else reject(new Error(`cmd.exe exited with code ${code}`));
				});
			});

			const raw = readFileSync(outPath, "utf8").trim();
			const actual = JSON.parse(raw) as string[];
			expect(actual).toEqual(testArgs);
		},
	);
});

describe("windowsExecutableCandidates", () => {
	it.each([
		{ name: "uv", pathext: ".COM;.EXE;.BAT;.CMD", expected: ["uv", "uv.com", "uv.exe", "uv.bat", "uv.cmd"] },
		{ name: "uv.exe", pathext: ".EXE;.CMD", expected: ["uv.exe"] },
		{ name: "build.cmd", pathext: ".COM;.EXE;.BAT;.CMD", expected: ["build.cmd"] },
		{ name: "UV.CMD", pathext: ".cmd;.exe", expected: ["UV.CMD"] },
		{ name: "uv.exe", pathext: undefined, expected: ["uv.exe"] },
		{ name: "uv", pathext: ".EXE;.exe;.BAT;.bat", expected: ["uv", "uv.exe", "uv.bat"] },
		{ name: "uv", pathext: "", expected: ["uv", "uv.COM", "uv.EXE", "uv.BAT", "uv.CMD"] },
		{ name: "uv", pathext: ".EXE; .BAT", expected: ["uv", "uv.exe", "uv.bat"] },
		{ name: "uv", pathext: ".JS;.EXE;.VBS;.CMD", expected: ["uv", "uv.exe", "uv.cmd"] },
	])("resolves $name with PATHEXT $pathext", ({ name, pathext, expected }) => {
		expect(windowsExecutableCandidates(name, pathext)).toEqual(expected);
	});
});

describe("Windows kernel subprocesses", () => {
	const originalPlatform = process.platform;
	let originalEnv: NodeJS.ProcessEnv;

	beforeEach(() => {
		originalEnv = { ...process.env };
		spawn.mockReset().mockImplementation(() => {
			throw new Error("spawn refused by test");
		});
		Object.defineProperty(process, "platform", { value: "win32" });
		process.env.PYTHONUTF8 = "0";
	});

	afterEach(() => {
		Object.defineProperty(process, "platform", { value: originalPlatform });
		process.env = originalEnv;
		spawn.mockReset();
	});

	it("forces UTF-8 for the hidden background Python bootstrap without changing the parent environment", async () => {
		process.env.PRIME_AGENT_KERNEL_PYTHON = join(tempDir, "python.exe");
		await expect(ensureKernelPython()).rejects.toThrow("PRIME_AGENT_KERNEL_PYTHON");
		expect(spawn.mock.calls[0]?.[2]).toMatchObject({ windowsHide: true, stdio: "ignore", env: { PYTHONUTF8: "1" } });
		expect(process.env.PYTHONUTF8).toBe("0");
	});

	it.each(["cmd", "bat"])("rejects a .%s Python override instead of accepting an unowned child", async (extension) => {
		process.env.PRIME_AGENT_KERNEL_PYTHON = join(tempDir, `Python & tools!.${extension}`);
		await expect(ensureKernelPython()).rejects.toThrow("must point directly to a Python executable");
		expect(spawn).not.toHaveBeenCalled();
	});

	it("finds a uv.cmd shim through PATHEXT and launches it hidden", async () => {
		delete process.env.PRIME_AGENT_KERNEL_PYTHON;
		process.env.PRIME_AGENT_KERNEL_VENV = join(tempDir, "venv");
		process.env.PATH = tempDir;
		process.env.PATHEXT = ".CMD";
		const uv = join(tempDir, "uv.cmd");
		writeFileSync(uv, "@echo off\r\n");
		chmodSync(uv, 0o755);

		await expect(ensureKernelPython({ onProgress: () => {} })).rejects.toThrow("spawn refused by test");

		const call = spawn.mock.calls.at(-1);
		expect(call?.[0]).toBe(process.env.ComSpec ?? "cmd.exe");
		expect(call?.[2]).toMatchObject({ windowsHide: true, windowsVerbatimArguments: true, stdio: "ignore" });
		expect(Object.values(call?.[2]?.env ?? {})).toContain(uv);
	});

	it("launches the canonical piped CPython REPL directly with UTF-8", async () => {
		const python = join(tempDir, "python.exe");
		const manager = new ReplKernelManager({ python, cwd: tempDir, env: { PYTHONUTF8: "0" } });
		try {
			await expect(manager.start()).rejects.toThrow("spawn refused by test");
			const call = spawn.mock.calls.at(-1);
			expect(call?.[0]).toBe(python);
			expect(call?.[1]).toEqual(["-m", "rlm.repl"]);
			expect(call?.[2]).toMatchObject({
				windowsHide: true,
				stdio: ["pipe", "pipe", "pipe"],
				env: { PYTHONUTF8: "1", PRIME_AGENT_KERNEL_OWNER_PID: String(process.pid) },
			});
			expect(call?.[2]?.windowsVerbatimArguments).toBeUndefined();
		} finally {
			await manager.shutdown();
		}
	});

	it("preserves the configured Python encoding and direct launch outside Windows", async () => {
		Object.defineProperty(process, "platform", { value: "linux" });
		const python = join(tempDir, "python.cmd");
		process.env.PRIME_AGENT_KERNEL_PYTHON = python;
		await expect(ensureKernelPython()).rejects.toThrow("PRIME_AGENT_KERNEL_PYTHON");
		expect(spawn.mock.calls[0]?.[0]).toBe(python);
		expect(spawn.mock.calls[0]?.[2]?.env?.PYTHONUTF8).toBe("0");
	});
});

function createFakeChild(options: {
	exitCode: number;
	stdoutData?: string;
	emitExitBeforeStdout?: boolean;
}): childProcess.ChildProcess {
	const child = new EventEmitter() as unknown as childProcess.ChildProcess;
	const stdout = new PassThrough();
	(child as { stdout: PassThrough | null }).stdout = options.stdoutData !== undefined ? stdout : null;
	queueMicrotask(() => {
		if (options.emitExitBeforeStdout && options.stdoutData !== undefined) {
			child.emit("exit", options.exitCode, null);
			queueMicrotask(() => {
				stdout.end(options.stdoutData);
				child.emit("close", options.exitCode, null);
			});
			return;
		}
		if (options.stdoutData !== undefined) {
			stdout.end(options.stdoutData);
		}
		child.emit("exit", options.exitCode, null);
		child.emit("close", options.exitCode, null);
	});
	return child;
}

function makeSkillFixture(rootDir: string, name: string): KernelPythonSkill {
	const packagePath = join(rootDir, "skills", name);
	const importName = name.replaceAll("-", "_");
	const pyprojectPath = join(packagePath, "pyproject.toml");
	mkdirSync(join(packagePath, "src", importName), { recursive: true });
	writeFileSync(pyprojectPath, `[project]\nname = "${name}"\nversion = "0.1.0"\n`, "utf8");
	writeFileSync(join(packagePath, "src", importName, "__init__.py"), "def ok(): return True\n", "utf8");
	return { name, importName, packagePath, pyprojectPath };
}

function hashFile(filePath: string): string {
	return `sha256:${createHash("sha256").update(readFileSync(filePath)).digest("hex")}`;
}

describe("kernel bootstrap cross-platform edge cases", () => {
	const originalPlatform = process.platform;
	let originalEnv: NodeJS.ProcessEnv;
	let runtimeIdentity = "";

	beforeEach(async () => {
		runtimeIdentity = await resolveRuntimeIdentity();
		originalEnv = { ...process.env };
		spawn.mockReset();
		delete process.env.PRIME_AGENT_KERNEL_PYTHON;
		delete process.env.PRIME_AGENT_KERNEL_VENV;
	});

	afterEach(() => {
		Object.defineProperty(process, "platform", { value: originalPlatform });
		process.env = originalEnv;
		spawn.mockReset();
	});

	it("drains piped stdout until close even when exit fires before stdout chunks arrive", async () => {
		const venv = join(tempDir, "kernel-venv");
		const python = kernelVenvPython(venv);
		const binDir = join(tempDir, "fake-bin");
		const uvExe = join(binDir, process.platform === "win32" ? "uv.exe" : "uv");
		mkdirSync(binDir, { recursive: true });
		mkdirSync(join(venv, process.platform === "win32" ? "Scripts" : "bin"), { recursive: true });
		writeFileSync(uvExe, "");
		chmodSync(uvExe, 0o755);
		writeFileSync(python, "");

		const skillA = makeSkillFixture(tempDir, "agent-a");
		const skillB = makeSkillFixture(tempDir, "agent-b");
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 9,
				runtime: runtimeIdentity,
				snapshot: "dill",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [skillA, skillB].map((skill) => ({
					importName: skill.importName,
					packagePath: resolve(skill.packagePath),
					pyprojectPath: resolve(skill.pyprojectPath),
					pyprojectHash: hashFile(skill.pyprojectPath),
				})),
			})}\n`,
		);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.PATH = binDir;

		const uvCalls: string[][] = [];
		spawn.mockImplementation((command, args) => {
			const argv = Array.isArray(args) ? args.map(String) : [];
			if (command === uvExe) {
				uvCalls.push(argv);
				return createFakeChild({ exitCode: 0 });
			}
			const code = argv[1] ?? "";
			if (code.includes("json.dumps") && code.includes("find_spec")) {
				return createFakeChild({
					exitCode: 0,
					stdoutData: '["agent_b"]\n',
					emitExitBeforeStdout: true,
				});
			}
			if (code.includes("_harness_methods") && code.includes("find_spec")) {
				return createFakeChild({ exitCode: 1 });
			}
			return createFakeChild({ exitCode: 0 });
		});

		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(python);
		expect(uvCalls).toEqual([["pip", "install", "--python", python, "--editable", resolve(skillB.packagePath)]]);
	});

	it("falls back to --offline when online editable skill installation fails", async () => {
		const venv = join(tempDir, "kernel-venv");
		const python = kernelVenvPython(venv);
		const binDir = join(tempDir, "fake-bin");
		const uvExe = join(binDir, process.platform === "win32" ? "uv.exe" : "uv");
		mkdirSync(binDir, { recursive: true });
		mkdirSync(join(venv, process.platform === "win32" ? "Scripts" : "bin"), { recursive: true });
		writeFileSync(uvExe, "");
		chmodSync(uvExe, 0o755);
		writeFileSync(python, "");

		const skillA = makeSkillFixture(tempDir, "edit");
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 9,
				runtime: runtimeIdentity,
				snapshot: "dill",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [],
			})}\n`,
		);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.PATH = binDir;

		const uvCalls: string[][] = [];
		spawn.mockImplementation((command, args) => {
			const argv = Array.isArray(args) ? args.map(String) : [];
			if (command === uvExe) {
				uvCalls.push(argv);
				return createFakeChild({ exitCode: argv.includes("--offline") ? 0 : 1 });
			}
			return createFakeChild({ exitCode: 0 });
		});

		await expect(ensureKernelPython({ pythonSkills: [skillA] })).resolves.toBe(python);
		expect(uvCalls).toEqual([
			["pip", "install", "--python", python, "--editable", resolve(skillA.packagePath)],
			["pip", "install", "--offline", "--python", python, "--editable", resolve(skillA.packagePath)],
		]);
		const marker = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(marker.pythonSkills.map((s: { importName: string }) => s.importName)).toEqual(["edit"]);
	});

	it("rebuilds a legacy schema-4 unhashed pythonSkills marker on Python 3.11+ instead of upgrading in-place", async () => {
		const venv = join(tempDir, "kernel-venv");
		const python = kernelVenvPython(venv);
		const binDir = join(tempDir, "fake-bin");
		const uvExe = join(binDir, process.platform === "win32" ? "uv.exe" : "uv");
		mkdirSync(binDir, { recursive: true });
		mkdirSync(join(venv, process.platform === "win32" ? "Scripts" : "bin"), { recursive: true });
		writeFileSync(uvExe, "");
		chmodSync(uvExe, 0o755);
		writeFileSync(python, "");

		const legacySkill = makeSkillFixture(tempDir, "legacy-skill");
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 4,
				runtime: "prime-agent-runtime",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [
					{
						importName: legacySkill.importName,
						packagePath: legacySkill.packagePath,
						pyprojectPath: legacySkill.pyprojectPath,
					},
				],
			})}\n`,
		);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.PATH = binDir;

		const uvCalls: string[][] = [];
		spawn.mockImplementation((command, args) => {
			const argv = Array.isArray(args) ? args.map(String) : [];
			if (command === uvExe) {
				uvCalls.push(argv);
				if (argv[0] === "venv") {
					mkdirSync(join(venv, process.platform === "win32" ? "Scripts" : "bin"), { recursive: true });
					writeFileSync(python, "");
				}
				return createFakeChild({ exitCode: 0 });
			}
			return createFakeChild({ exitCode: 0 });
		});

		await expect(ensureKernelPython({ onProgress: () => {} })).resolves.toBe(python);
		expect(uvCalls.some((argv) => argv[0] === "venv" && argv[1] === venv)).toBe(true);
		expect(uvCalls.some((argv) => argv.includes("--reinstall-package"))).toBe(false);
	});

	it("ignores whitespace-only PRIME_AGENT_KERNEL_PYTHON / PRIME_AGENT_KERNEL_VENV and trims padded overrides", async () => {
		const venv = join(tempDir, "kernel-venv");
		const python = kernelVenvPython(venv);
		mkdirSync(join(venv, process.platform === "win32" ? "Scripts" : "bin"), { recursive: true });
		writeFileSync(python, "");
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 9,
				runtime: runtimeIdentity,
				snapshot: "dill",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [],
			})}\n`,
		);

		// Whitespace-only PRIME_AGENT_KERNEL_PYTHON falls through to managed venv.
		process.env.PRIME_AGENT_KERNEL_PYTHON = "   \t ";
		process.env.PRIME_AGENT_KERNEL_VENV = `  ${venv}  `;
		spawn.mockImplementation(() => createFakeChild({ exitCode: 0 }));
		await expect(ensureKernelPython()).resolves.toBe(python);

		// Whitespace-only PRIME_AGENT_KERNEL_VENV falls back to default venv dir; Windows ~\ expands homedir.
		process.env.PRIME_AGENT_KERNEL_VENV = "   ";
		expect(getKernelVenvDir()).toBe(join(homedir(), ".prime", "agent", "kernel-venv"));
		Object.defineProperty(process, "platform", { value: "win32" });
		process.env.PRIME_AGENT_KERNEL_VENV = "  ~\\custom-desktop-venv  ";
		expect(getKernelVenvDir()).toBe(resolve(join(homedir(), "custom-desktop-venv")));

		// Padded PRIME_AGENT_KERNEL_PYTHON override is trimmed before validation.
		Object.defineProperty(process, "platform", { value: originalPlatform });
		const customPy = join(tempDir, "custom-python");
		process.env.PRIME_AGENT_KERNEL_PYTHON = `  ${customPy}  `;
		await expect(ensureKernelPython()).resolves.toBe(resolve(customPy));
	});

	it("matches recorded Windows skill paths case-insensitively without invoking uv", async () => {
		Object.defineProperty(process, "platform", { value: "win32" });
		const venv = join(tempDir, "kernel-venv");
		const python = kernelVenvPython(venv, "win32");
		mkdirSync(join(venv, "Scripts"), { recursive: true });
		writeFileSync(python, "");

		const skill = makeSkillFixture(tempDir, "edit");
		const resolvedPkg = resolve(skill.packagePath);
		const resolvedPyproject = resolve(skill.pyprojectPath);
		const flippedCase = (p: string): string =>
			[...p].map((ch) => (ch === ch.toLowerCase() ? ch.toUpperCase() : ch.toLowerCase())).join("");
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 9,
				runtime: runtimeIdentity,
				snapshot: "dill",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [
					{
						importName: skill.importName,
						packagePath: flippedCase(resolvedPkg),
						pyprojectPath: flippedCase(resolvedPyproject),
						pyprojectHash: hashFile(skill.pyprojectPath),
					},
				],
			})}\n`,
		);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		spawn.mockImplementation((command) => {
			if (command === python) return createFakeChild({ exitCode: 0 });
			throw new Error(`unexpected spawn of ${command}`);
		});

		await expect(ensureKernelPython({ pythonSkills: [skill] })).resolves.toBe(python);
		expect(spawn).toHaveBeenCalledTimes(1);
	});

	it("strips surrounding quotes from Windows PATH entries and probes default uv locations", () => {
		expect(parsePathEntries('"C:\\Program Files\\uv"; "D:\\Tools\\bin";;C:\\Windows', "win32")).toEqual([
			"C:\\Program Files\\uv",
			"D:\\Tools\\bin",
			"C:\\Windows",
		]);
		expect(parsePathEntries("/usr/local/bin::/opt/bin", "linux")).toEqual(["/usr/local/bin", "/opt/bin"]);
		expect(getUvInstallCommand("win32")).toContain("irm https://astral.sh/uv/install.ps1 | iex");
		expect(getUvInstallCommand("linux")).toContain("curl -LsSf https://astral.sh/uv/install.sh | sh");
		expect(defaultUvCandidatePaths("/fake/home", "win32")).toEqual([
			join("/fake/home", ".local", "bin", "uv.exe"),
			join("/fake/home", ".cargo", "bin", "uv.exe"),
		]);
		expect(defaultUvCandidatePaths("/fake/home", "darwin")).toEqual([
			join("/fake/home", ".local", "bin", "uv"),
			join("/fake/home", ".cargo", "bin", "uv"),
		]);
	});

	it("finds uv.exe inside a quoted Windows PATH directory with spaces", async () => {
		Object.defineProperty(process, "platform", { value: "win32" });
		const quotedDir = join(tempDir, "Program Files", "uv bin");
		const uvExe = join(quotedDir, "uv.exe");
		mkdirSync(quotedDir, { recursive: true });
		writeFileSync(uvExe, "");
		chmodSync(uvExe, 0o755);

		process.env.PRIME_AGENT_KERNEL_VENV = join(tempDir, "venv");
		process.env.USERPROFILE = join(tempDir, "empty-profile");
		process.env.PATH = `"${quotedDir}";"${join(tempDir, "missing")}"`;
		process.env.PATHEXT = ".EXE";

		spawn.mockImplementation(() => {
			throw new Error("spawn refused by test");
		});

		await expect(ensureKernelPython({ onProgress: () => {} })).rejects.toThrow("spawn refused by test");
		expect(spawn.mock.calls.at(-1)?.[0]).toBe(uvExe);
	});

	it("probes %USERPROFILE%\\.cargo\\bin\\uv.exe on Windows when PATH lacks uv", async () => {
		Object.defineProperty(process, "platform", { value: "win32" });
		const profileDir = join(tempDir, "profile");
		const cargoUv = join(profileDir, ".cargo", "bin", "uv.exe");
		mkdirSync(join(profileDir, ".cargo", "bin"), { recursive: true });
		writeFileSync(cargoUv, "");
		chmodSync(cargoUv, 0o755);

		process.env.PRIME_AGENT_KERNEL_VENV = join(tempDir, "venv");
		process.env.USERPROFILE = profileDir;
		process.env.PATH = "";

		spawn.mockImplementation(() => {
			throw new Error("spawn refused by test");
		});

		await expect(ensureKernelPython({ onProgress: () => {} })).rejects.toThrow("spawn refused by test");
		expect(spawn.mock.calls.at(-1)?.[0]).toBe(cargoUv);
	});

	it("uses PowerShell with windowsHide instead of POSIX sh when installing uv on Windows", async () => {
		Object.defineProperty(process, "platform", { value: "win32" });
		const profileDir = join(tempDir, "win-profile");
		const installedUv = join(profileDir, ".local", "bin", "uv.exe");
		const venv = join(tempDir, "venv");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.USERPROFILE = profileDir;
		process.env.PATH = "";
		delete process.env.PRIME_AGENT_INSTALL_UV;

		await expect(ensureKernelPython({ onProgress: () => {} })).rejects.toThrow(
			/irm https:\/\/astral\.sh\/uv\/install\.ps1 \| iex/,
		);
		expect(spawn).not.toHaveBeenCalled();

		process.env.PRIME_AGENT_INSTALL_UV = "1";
		spawn.mockImplementation((command) => {
			if (command === "powershell.exe") {
				mkdirSync(join(profileDir, ".local", "bin"), { recursive: true });
				writeFileSync(installedUv, "");
				chmodSync(installedUv, 0o755);
				return createFakeChild({ exitCode: 0 });
			}
			throw new Error(`next step invoked: ${String(command)}`);
		});

		await expect(ensureKernelPython({ onProgress: () => {} })).rejects.toThrow(`next step invoked: ${installedUv}`);
		const psCall = spawn.mock.calls[0];
		expect(psCall?.[0]).toBe("powershell.exe");
		expect(psCall?.[1]).toEqual([
			"-NoProfile",
			"-ExecutionPolicy",
			"Bypass",
			"-Command",
			"irm https://astral.sh/uv/install.ps1 | iex",
		]);
		expect(psCall?.[2]).toMatchObject({ windowsHide: true, stdio: "ignore" });
	});
});
