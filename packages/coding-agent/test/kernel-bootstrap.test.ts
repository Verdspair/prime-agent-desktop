import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { stat, utimes } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
	DEFAULT_RLM_EXTRA_IMPORT_NAMES,
	DEFAULT_RLM_EXTRA_UV_ARGS,
	ensureKernelPython,
	type KernelPythonSkill,
	kernelVenvPython,
	resolveRuntimeIdentity,
} from "../src/core/kernel/bootstrap.js";

const renameFault = vi.hoisted(() => ({ remaining: 0 }));
vi.mock("node:fs/promises", async (importOriginal) => {
	const actual = await importOriginal<typeof import("node:fs/promises")>();
	const rename: typeof actual.rename = async (from, to) => {
		if (renameFault.remaining === 0) return actual.rename(from, to);
		renameFault.remaining -= 1;
		throw new Error("EBUSY: marker held open");
	};
	return { ...actual, rename };
});

const tsxPath = resolve(__dirname, "../../../node_modules/tsx/dist/cli.mjs");
const kernelSyncChildPath = resolve(__dirname, "helpers/kernel-sync-child.ts");

let tempDir = "";
let originalEnv: NodeJS.ProcessEnv;
let runtimeIdentity = "";

function pyprojectHash(pyprojectPath: string): string {
	return `sha256:${createHash("sha256").update(readFileSync(pyprojectPath)).digest("hex")}`;
}

function writeExecutable(filePath: string, content: string): void {
	writeFileSync(filePath, content);
	chmodSync(filePath, 0o755);
}

function writeBootstrapVersion(venv: string, pythonSkills: readonly KernelPythonSkill[] = []): void {
	writeFileSync(
		join(venv, ".bootstrap-version"),
		`${JSON.stringify({
			schema: 9,
			runtime: runtimeIdentity,
			snapshot: "dill",
			extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
			pythonSkills: pythonSkills.map((skill) => ({
				importName: skill.importName,
				packagePath: skill.packagePath,
				pyprojectPath: skill.pyprojectPath,
				pyprojectHash: pyprojectHash(skill.pyprojectPath),
			})),
		})}\n`,
	);
}

function createPythonSkill(name = "web-search"): KernelPythonSkill {
	const packagePath = join(tempDir, "skills", name);
	const importName = name.replaceAll("-", "_");
	const pyprojectPath = join(packagePath, "pyproject.toml");
	mkdirSync(join(packagePath, "src", importName), { recursive: true });
	writeFileSync(
		pyprojectPath,
		`[project]
name = "${name}"
version = "0.1.0"
`,
	);
	writeFileSync(join(packagePath, "src", importName, "__init__.py"), "async def run():\n    return 'ok'\n");
	return {
		name,
		importName,
		packagePath,
		pyprojectPath,
	};
}

function createPythonSkillWithDependency(name: string, dependencyName: string): KernelPythonSkill {
	const skill = createPythonSkill(name);
	writeFileSync(
		skill.pyprojectPath,
		`[project]
name = "${name}"
version = "0.1.0"
dependencies = ["${dependencyName}"]
`,
	);
	return skill;
}

function writeFakePython(
	filePath: string,
	importableModules: readonly string[],
	deniedProbes: readonly string[] = [],
): void {
	const cases = importableModules.map((moduleName) => `    "import ${moduleName}") exit 0 ;;`).join("\n");
	const denyCases = deniedProbes.map((probe) => `    *"${probe}"*) exit 1 ;;`).join("\n");
	const runtimeCase =
		importableModules.includes("rlm") && !deniedProbes.includes("_harness_methods")
			? '    *"_harness_methods"*) exit 0 ;;'
			: "";
	writeExecutable(
		filePath,
		[
			"#!/bin/sh",
			'if [ "$1" = "-c" ]; then',
			'  case "$2" in',
			cases,
			denyCases,
			runtimeCase,
			"    *) exit 1 ;;",
			"  esac",
			"fi",
			"exit 0",
			"",
		].join("\n"),
	);
}

function writeCompatibleFakePython(
	filePath: string,
	options: {
		importableModules?: readonly string[];
		runtimeReady?: boolean;
		missingSpecsFile?: string;
	} = {},
): void {
	const importableModules = options.importableModules ?? ["rlm", "dill", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES];
	const runtimeReady = options.runtimeReady ?? true;
	const missingSpecsFile = options.missingSpecsFile ?? "";
	const importCases = importableModules.map((moduleName) => `    "import ${moduleName}") exit 0 ;;`);
	const specGuard = missingSpecsFile
		? [
				'    *"json.dumps"*"find_spec"*)',
				"      shift 2",
				'      out="["',
				'      sep=""',
				'      for name in "$@"; do',
				`        if [ -f "${missingSpecsFile}" ] && grep -Fxq "$name" "${missingSpecsFile}"; then`,
				'          out="$out$sep\\"$name\\""',
				'          sep=","',
				"        fi",
				"      done",
				'      printf "%s]\\n" "$out"',
				"      exit 0 ;;",
			]
		: [];
	const runtimeCase = runtimeReady
		? missingSpecsFile
			? [
					'    *"_harness_methods"*"find_spec"*)',
					`      if [ -f "${missingSpecsFile}" ]; then`,
					`        while IFS= read -r missing_mod; do`,
					'          [ -z "$missing_mod" ] && continue',
					'          case "$2" in *"\\"$missing_mod\\""*) exit 1 ;; esac',
					`        done < "${missingSpecsFile}"`,
					"      fi",
					"      exit 0 ;;",
					'    *"_harness_methods"*) exit 0 ;;',
				]
			: ['    *"_harness_methods"*) exit 0 ;;']
		: [];
	writeExecutable(
		filePath,
		[
			"#!/bin/sh",
			'if [ "$1" = "-c" ]; then',
			'  case "$2" in',
			'    *"sys.version_info >= (3, 11)"*) exit 0 ;;',
			...specGuard,
			...importCases,
			...runtimeCase,
			"    *) exit 1 ;;",
			"  esac",
			"fi",
			"exit 0",
			"",
		].join("\n"),
	);
}

function installFakeUv(): string {
	const binDir = join(tempDir, "bin");
	mkdirSync(binDir, { recursive: true });
	const logPath = join(tempDir, "uv.log");
	const extraImportCases = DEFAULT_RLM_EXTRA_IMPORT_NAMES.map((moduleName) => `    "import ${moduleName}") exit 0 ;;`);
	process.env.UV_LOG = logPath;
	process.env.PATH = `${binDir}${process.env.PATH ? `:${process.env.PATH}` : ""}`;
	writeExecutable(
		join(binDir, "uv"),
		[
			"#!/bin/sh",
			"set -e",
			'printf "%s\\n" "$*" >> "$UV_LOG"',
			'if [ "$1" = "python" ]; then',
			"  exit 0",
			"fi",
			'if [ "$1" = "venv" ]; then',
			'  venv="$2"',
			'  mkdir -p "$venv/bin"',
			"  cat > \"$venv/bin/python\" <<'PY'",
			"#!/bin/sh",
			'if [ "$1" = "-c" ]; then',
			'  case "$2" in',
			'    "import rlm") exit 0 ;;',
			...extraImportCases,
			'    *"_harness_methods"*) exit 0 ;;',
			"    *) exit 1 ;;",
			"  esac",
			"fi",
			"exit 0",
			"PY",
			'  chmod +x "$venv/bin/python"',
			"  exit 0",
			"fi",
			'if [ "$1" = "pip" ]; then',
			'  marker_file=""',
			'  seen_editable=""',
			'  prev=""',
			'  seen_offline=""',
			'  for arg in "$@"; do',
			'    if [ "$prev" = "--python" ]; then',
			'      marker_file="$(dirname "$arg")/../.bootstrap-version"',
			"    fi",
			'    if [ "$arg" = "--editable" ]; then',
			"      seen_editable=1",
			"    fi",
			'    if [ "$arg" = "--offline" ]; then',
			"      seen_offline=1",
			"    fi",
			'    if [ "$UV_HANG_ARG" != "" ] && [ "$arg" = "$UV_HANG_ARG" ]; then',
			"      sleep 30",
			"    fi",
			'    if [ "$UV_FAIL_ARG" != "" ] && [ "$arg" = "$UV_FAIL_ARG" ]; then',
			"      exit 1",
			"    fi",
			'    if [ "$prev" = "--editable" ] && [ "$UV_MISSING_SPECS_FILE" != "" ] && [ -f "$UV_MISSING_SPECS_FILE" ]; then',
			'      installed_mod=$(basename "$arg" | tr "-" "_")',
			'      grep -Fxv "$installed_mod" "$UV_MISSING_SPECS_FILE" > "$UV_MISSING_SPECS_FILE.tmp" || true',
			'      mv "$UV_MISSING_SPECS_FILE.tmp" "$UV_MISSING_SPECS_FILE"',
			"    fi",
			'    prev="$arg"',
			"  done",
			'  if [ "$UV_FAIL_ALL_PIP" = "1" ]; then',
			"    exit 1",
			"  fi",
			'  if [ "$UV_FAIL_ONLINE" = "1" ] && [ "$seen_offline" = "" ]; then',
			"    exit 1",
			"  fi",
			'  if [ "$seen_editable" != "" ] && [ "$marker_file" != "" ]; then',
			'    if [ -f "$marker_file" ]; then',
			'      printf "MARKER %s\n" "$(cat "$marker_file")" >> "$UV_LOG"',
			"    else",
			'      printf "MARKER missing\n" >> "$UV_LOG"',
			"    fi",
			"  fi",
			"  exit 0",
			"fi",
			"exit 2",
			"",
		].join("\n"),
	);
	return logPath;
}

describe("kernel bootstrap", () => {
	beforeEach(async () => {
		runtimeIdentity = await resolveRuntimeIdentity();
		originalEnv = { ...process.env };
		tempDir = mkdtempSync(join(tmpdir(), "prime-agent-kernel-bootstrap-"));
		process.env.HOME = tempDir;
		process.env.PATH = originalEnv.PATH ?? "";
		delete process.env.PRIME_AGENT_KERNEL_PYTHON;
		delete process.env.PRIME_AGENT_KERNEL_VENV;
		delete process.env.XDG_DATA_HOME;
	});

	afterEach(() => {
		renameFault.remaining = 0;
		process.env = originalEnv;
		if (tempDir) {
			rmSync(tempDir, { recursive: true, force: true });
			tempDir = "";
		}
	});

	it("bootstraps a missing venv with uv, the runtime, extras and editable Python skills", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const pythonSkill = createPythonSkill();
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(ensureKernelPython({ pythonSkills: [pythonSkill] })).resolves.toBe(join(venv, "bin", "python"));

		const log = readFileSync(logPath, "utf8");
		expect(log).toContain("python install 3.11");
		expect(log).toContain(`venv ${venv} --python 3.11`);
		expect(log).not.toContain("--seed");
		expect(log).toContain("pip install --python");
		expect(log).not.toContain("ipykernel");
		expect(log).toContain("prime-agent-runtime");
		expect(log).toContain("dill");
		expect(log).toContain(`--editable ${pythonSkill.packagePath}`);
		for (const uvArg of DEFAULT_RLM_EXTRA_UV_ARGS) {
			expect(log).toContain(uvArg);
		}

		// The on-disk manifest is what every later warm-start decision reads.
		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version).toEqual({
			schema: 9,
			runtime: runtimeIdentity,
			snapshot: "dill",
			extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
			pythonSkills: [
				{
					importName: pythonSkill.importName,
					packagePath: pythonSkill.packagePath,
					pyprojectPath: pythonSkill.pyprojectPath,
					pyprojectHash: pyprojectHash(pythonSkill.pyprojectPath),
				},
			],
		});
		expect(version.runtime).toMatch(/^sha256:/);
	});

	it.each([
		{ name: "a sibling skill directory", packageName: undefined, dependency: "attach-image" },
		{
			name: "a sibling whose package and directory names differ",
			packageName: "prime-agent-skill-attach-image",
			dependency: "prime-agent-skill-attach-image",
		},
		{
			name: "a dependency declared with extras and a version bound",
			packageName: undefined,
			dependency: "attach-image[httpx]>4.0.0",
		},
	])("installs $name as an editable package", async ({ packageName, dependency }) => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const dependencySkill = createPythonSkill("attach-image");
		if (packageName) {
			writeFileSync(dependencySkill.pyprojectPath, `[project]\nname = "${packageName}"\nversion = "0.1.0"\n`);
		}
		const dependentSkill = createPythonSkillWithDependency("orchestration-heartbeat", dependency);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(ensureKernelPython({ pythonSkills: [dependentSkill] })).resolves.toBe(join(venv, "bin", "python"));

		const log = readFileSync(logPath, "utf8");
		expect(log).toContain(`--editable ${dependencySkill.packagePath}`);
		expect(log).toContain(`--editable ${dependentSkill.packagePath}`);
	});

	it("keeps the previous marker and surfaces the error when every marker swap fails", async () => {
		installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		const markerPath = join(venv, ".bootstrap-version");
		mkdirSync(join(venv, "bin"), { recursive: true });
		writeFakePython(python, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES]);
		writeBootstrapVersion(venv, [createPythonSkill()]);
		const marker = readFileSync(markerPath, "utf8");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		renameFault.remaining = 3;

		await expect(ensureKernelPython({ pythonSkills: [createPythonSkill("agent-b")] })).rejects.toThrow(/EBUSY/);

		expect(readFileSync(markerPath, "utf8")).toBe(marker);
		expect(existsSync(`${markerPath}.tmp`)).toBe(false);
	});

	it("keeps a synced venv with a sibling dependency zero-cost across later and no-skill calls", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		createPythonSkill("agent-b");
		const pythonSkill = createPythonSkillWithDependency("agent-a", "agent-b");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(ensureKernelPython({ pythonSkills: [pythonSkill] })).resolves.toBe(join(venv, "bin", "python"));
		const syncedLog = readFileSync(logPath, "utf8");
		await utimes(join(venv, ".bootstrap-version"), 0, 0);

		await expect(ensureKernelPython()).resolves.toBe(join(venv, "bin", "python"));
		await expect(ensureKernelPython({ pythonSkills: [pythonSkill] })).resolves.toBe(join(venv, "bin", "python"));

		expect(readFileSync(logPath, "utf8")).toBe(syncedLog);
		expect((await stat(join(venv, ".bootstrap-version"))).mtimeMs).toBe(0);
	});

	it("retries a busy marker swap before the first install and keeps a failed skill out of the record", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const installedSkill = createPythonSkill("agent-a");
		const brokenSkill = createPythonSkill("agent-b");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.UV_FAIL_ARG = brokenSkill.packagePath;
		renameFault.remaining = 2;

		await expect(ensureKernelPython({ pythonSkills: [installedSkill, brokenSkill] })).resolves.toBe(
			join(venv, "bin", "python"),
		);
		const markers = readFileSync(logPath, "utf8")
			.split("\n")
			.filter((line) => line.startsWith("MARKER "))
			.map((probe) => probe.slice("MARKER ".length));
		expect(JSON.parse(markers[0]).pythonSkills).toEqual([]);
		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version.pythonSkills.map((skill: { importName: string }) => skill.importName)).toEqual([
			installedSkill.importName,
		]);
	});

	// test-policy: allow explicit-test-timeout -- bounds real killed tsx respawn and resume variance, not the assertion
	it("resumes a real killed mid-sync process without rebuilding the venv", { timeout: 60_000 }, async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		const staleSkill = createPythonSkill("agent-a");
		const recordedSkill = createPythonSkill("agent-b");
		const hangingSkill = createPythonSkill("agent-c");
		mkdirSync(join(venv, "bin"), { recursive: true });
		writeFakePython(python, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES]);
		writeBootstrapVersion(venv, [staleSkill, recordedSkill]);
		writeFileSync(staleSkill.pyprojectPath, `[project]\nname = "${staleSkill.name}"\nversion = "0.2.0"\n`);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		const child = spawn(process.execPath, [tsxPath, kernelSyncChildPath], {
			env: {
				...process.env,
				KERNEL_SYNC_CHILD_SKILLS: JSON.stringify([staleSkill, recordedSkill, hangingSkill]),
				TSX_TSCONFIG_PATH: resolve(__dirname, "../../../tsconfig.json"),
				UV_HANG_ARG: hangingSkill.packagePath,
			},
			stdio: "ignore",
			detached: true,
		});
		try {
			const deadline = Date.now() + 30_000;
			while (Date.now() < deadline) {
				if (child.exitCode !== null || child.signalCode !== null) break;
				const log = existsSync(logPath) ? readFileSync(logPath, "utf8") : "";
				if (
					log.includes(`--editable ${staleSkill.packagePath}`) &&
					log.includes(`--editable ${hangingSkill.packagePath}`)
				) {
					break;
				}
				// test-policy: allow wall-clock-sleep -- polls the external fake-uv log appends; no in-process signal exists
				await sleep(50);
			}
		} finally {
			const pid = child.pid;
			if (pid !== undefined) {
				try {
					process.kill(-pid, "SIGKILL");
				} catch {
					child.kill("SIGKILL");
				}
			}
			await new Promise((resolve) => child.once("exit", resolve));
		}
		const versionAtKill = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(versionAtKill.pythonSkills.map((skill: { importName: string }) => skill.importName)).toEqual([
			staleSkill.importName,
			recordedSkill.importName,
		]);
		expect(versionAtKill.pythonSkills[0].pyprojectHash).toBe(pyprojectHash(staleSkill.pyprojectPath));

		await expect(ensureKernelPython({ pythonSkills: [staleSkill, recordedSkill, hangingSkill] })).resolves.toBe(
			python,
		);

		const lines = readFileSync(logPath, "utf8").split("\n");
		expect(lines.some((line) => line.startsWith(`venv ${venv} `))).toBe(false);
		expect(lines.filter((line) => line.includes(`--editable ${staleSkill.packagePath}`))).toHaveLength(1);
		expect(lines.filter((line) => line.includes(`--editable ${recordedSkill.packagePath}`))).toHaveLength(0);
		expect(lines.filter((line) => line.includes(`--editable ${hangingSkill.packagePath}`))).toHaveLength(2);
		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version.pythonSkills.map((skill: { importName: string }) => skill.importName)).toEqual([
			staleSkill.importName,
			recordedSkill.importName,
			hangingSkill.importName,
		]);
	});

	it("shares concurrent bootstrap work in one process", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(Promise.all([ensureKernelPython(), ensureKernelPython()])).resolves.toEqual([python, python]);

		const log = readFileSync(logPath, "utf8");
		expect(log.split("\n").filter((line) => line.startsWith(`venv ${venv} `))).toHaveLength(1);
	});

	it.each([
		{
			name: "reuses a current warm venv without invoking uv",
			rebuilds: false,
			prepare: (venv: string, python: string) => {
				writeFakePython(python, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES]);
				writeBootstrapVersion(venv);
			},
		},
		{
			name: "rebuilds when the recorded runtime hash no longer matches local source",
			rebuilds: true,
			prepare: (venv: string, python: string) => {
				writeFakePython(python, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES]);
				writeFileSync(
					join(venv, ".bootstrap-version"),
					`${JSON.stringify({
						schema: 9,
						runtime: "sha256:stale",
						snapshot: "dill",
						extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
						pythonSkills: [],
					})}\n`,
				);
			},
		},
		{
			name: "rebuilds a legacy unhashed Python skill manifest",
			rebuilds: true,
			prepare: (venv: string, python: string) => {
				const pythonSkill = createPythonSkill();
				writeFakePython(python, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES]);
				writeFileSync(
					join(venv, ".bootstrap-version"),
					`${JSON.stringify({
						schema: 4,
						runtime: "prime-agent-runtime",
						extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
						pythonSkills: [
							{
								importName: pythonSkill.importName,
								packagePath: pythonSkill.packagePath,
								pyprojectPath: pythonSkill.pyprojectPath,
							},
						],
					})}\n`,
				);
			},
		},
		{
			name: "rebuilds a venv whose rlm runtime is stale",
			rebuilds: true,
			prepare: (venv: string, python: string) => {
				// Imports rlm but fails the runtime-capability probe.
				writeFakePython(python, ["rlm"], ["_harness_methods"]);
				writeBootstrapVersion(venv);
			},
		},
		{
			name: "rebuilds a venv whose interpreter is missing entirely",
			rebuilds: true,
			prepare: (venv: string) => {
				writeBootstrapVersion(venv);
			},
		},
	])("$name", async ({ rebuilds, prepare }) => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		mkdirSync(join(venv, "bin"), { recursive: true });
		prepare(venv, python);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(ensureKernelPython()).resolves.toBe(python);

		// A warm venv that needs no work never runs uv, so the log may not exist at all.
		const log = existsSync(logPath) ? readFileSync(logPath, "utf8") : "";
		expect(log.includes(`venv ${venv} --python 3.11`)).toBe(rebuilds);
		if (rebuilds) {
			expect(JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8")).runtime).toBe(runtimeIdentity);
		}
	});

	it.each([
		{
			name: "accepts an interpreter carrying the runtime and every default extra",
			write: (path: string) => writeFakePython(path, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES]),
			withSkill: false,
			error: undefined,
		},
		{
			name: "accepts an interpreter that cannot import the Python skills",
			write: (path: string) => writeFakePython(path, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES]),
			withSkill: true,
			error: undefined,
		},
		{
			name: "rejects an interpreter missing a default extra package",
			write: (path: string) =>
				writeFakePython(path, ["rlm", ...DEFAULT_RLM_EXTRA_IMPORT_NAMES.filter((module) => module !== "yaml")]),
			withSkill: false,
			error: /default Python packages \(yaml \(PyYAML\)\)/,
		},
		{
			name: "rejects an interpreter with a stale rlm runtime",
			write: (path: string) => writeFakePython(path, ["dill"]),
			withSkill: false,
			error: /current prime-agent-runtime with callable rlm\.spawn/,
		},
		{
			name: "rejects an interpreter exposing only the legacy harness API",
			write: (path: string) => writeFakePython(path, ["rlm"], ["_harness_methods"]),
			withSkill: false,
			error: /current prime-agent-runtime with callable rlm\.spawn/,
		},
		{
			name: "rejects an interpreter with a pre-progress-note rlm runtime",
			write: (path: string) => writeFakePython(path, ["rlm"], ["progress_note"]),
			withSkill: false,
			error: /current prime-agent-runtime with callable rlm\.spawn, rlm\.create_session, rlm\.host_request, rlm\.progress_note/,
		},
		{
			name: "rejects an interpreter missing the runtime, without bootstrapping a venv",
			write: (path: string) => writeFakePython(path, []),
			withSkill: false,
			error: /PRIME_AGENT_KERNEL_PYTHON points to a Python missing/,
		},
	])("PRIME_AGENT_KERNEL_PYTHON $name", async ({ write, withSkill, error }) => {
		const overridePython = join(tempDir, "override-python");
		write(overridePython);
		process.env.PRIME_AGENT_KERNEL_PYTHON = overridePython;
		const options = withSkill ? { pythonSkills: [createPythonSkill()] } : {};

		if (error) {
			await expect(ensureKernelPython(options)).rejects.toThrow(error);
		} else {
			await expect(ensureKernelPython(options)).resolves.toBe(overridePython);
		}
	});

	it("resolves the venv python under Scripts\\python.exe on win32 (uv layout)", () => {
		const venv = join(tempDir, "kernel-venv");
		expect(kernelVenvPython(venv, "win32")).toBe(join(venv, "Scripts", "python.exe"));
		expect(kernelVenvPython(venv, "linux")).toBe(join(venv, "bin", "python"));
	});

	it("syncs built-in and newly added skills after a base-only bootstrap without recreating the venv", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const skillA = createPythonSkill("edit");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		// Step 1: Base-only bootstrap (e.g. DirectReplKernel / postinstall)
		await expect(ensureKernelPython()).resolves.toBe(join(venv, "bin", "python"));

		// Step 2: First real session syncs built-in skill
		await expect(ensureKernelPython({ pythonSkills: [skillA] })).resolves.toBe(join(venv, "bin", "python"));

		// Step 3: Later session adds a skill under a path containing spaces
		const spacedDir = join(tempDir, "Prime Agent Desktop.app", "Contents", "Resources", "skills", "agent-message");
		const spacedPyproject = join(spacedDir, "pyproject.toml");
		mkdirSync(join(spacedDir, "src", "agent_message"), { recursive: true });
		writeFileSync(spacedPyproject, '[project]\nname = "agent-message"\nversion = "0.1.0"\n');
		writeFileSync(join(spacedDir, "src", "agent_message", "__init__.py"), "def ok(): return True\n");
		const skillB: KernelPythonSkill = {
			name: "agent-message",
			importName: "agent_message",
			packagePath: spacedDir,
			pyprojectPath: spacedPyproject,
		};
		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(join(venv, "bin", "python"));

		const logLines = readFileSync(logPath, "utf8").split("\n");
		expect(logLines.filter((line) => line.startsWith(`venv ${venv} `))).toHaveLength(1);
		expect(logLines.filter((line) => line.includes(`--editable ${skillA.packagePath}`))).toHaveLength(1);
		expect(logLines.filter((line) => line.includes(`--editable ${skillB.packagePath}`))).toHaveLength(1);
		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version.pythonSkills.map((s: { importName: string }) => s.importName).sort()).toEqual([
			"agent_message",
			"edit",
		]);
	});

	it("satisfies subset callers without thrashing .bootstrap-version or re-invoking uv", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const skillA = createPythonSkill("agent-message");
		const skillB = createPythonSkill("refine");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		// Root session installs both skills
		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(join(venv, "bin", "python"));
		const syncedLog = readFileSync(logPath, "utf8");
		await utimes(join(venv, ".bootstrap-version"), 0, 0);

		// Child subagent omits `refine`, then next root session requests both again
		await expect(ensureKernelPython({ pythonSkills: [skillA] })).resolves.toBe(join(venv, "bin", "python"));
		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(join(venv, "bin", "python"));

		expect(readFileSync(logPath, "utf8")).toBe(syncedLog);
		expect((await stat(join(venv, ".bootstrap-version"))).mtimeMs).toBe(0);
	});

	it("supersedes moved skill paths by importName (including spaces) while preserving unrelated skills", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const skillA = createPythonSkill("agent-message");
		const skillB = createPythonSkill("refine");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(join(venv, "bin", "python"));

		const relocatedBase = join(
			tempDir,
			"Prime Agent Desktop.app",
			"Contents",
			"Resources",
			"runtime-root",
			"runtime",
			"dist",
			"skills",
			"agent-message",
		);
		const relocatedPyproject = join(relocatedBase, "pyproject.toml");
		mkdirSync(join(relocatedBase, "src", "agent_message"), { recursive: true });
		writeFileSync(relocatedPyproject, '[project]\nname = "agent-message"\nversion = "0.2.0"\n');
		writeFileSync(join(relocatedBase, "src", "agent_message", "__init__.py"), "async def run():\n    return 'ok'\n");
		const relocatedSkillA: KernelPythonSkill = {
			name: "agent-message",
			importName: "agent_message",
			packagePath: relocatedBase,
			pyprojectPath: relocatedPyproject,
		};

		await expect(ensureKernelPython({ pythonSkills: [relocatedSkillA] })).resolves.toBe(join(venv, "bin", "python"));

		const logLines = readFileSync(logPath, "utf8").split("\n");
		expect(logLines.filter((line) => line.startsWith(`venv ${venv} `))).toHaveLength(1);
		expect(logLines.filter((line) => line.includes(`--editable ${relocatedSkillA.packagePath}`))).toHaveLength(1);

		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version.pythonSkills).toHaveLength(2);
		expect(
			version.pythonSkills.find((s: { importName: string }) => s.importName === "agent_message")?.packagePath,
		).toBe(relocatedSkillA.packagePath);
		expect(version.pythonSkills.find((s: { importName: string }) => s.importName === "refine")?.packagePath).toBe(
			skillB.packagePath,
		);
	});

	it("purges a previously recorded skill when its update fails while keeping unrelated skills", async () => {
		installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const skillA = createPythonSkill("agent-a");
		const skillB = createPythonSkill("agent-b");
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(join(venv, "bin", "python"));

		writeFileSync(skillA.pyprojectPath, '[project]\nname = "agent-a"\nversion = "0.2.0"\n');
		process.env.UV_FAIL_ARG = skillA.packagePath;
		const warnings: string[] = [];
		await expect(
			ensureKernelPython({ pythonSkills: [skillA], onProgress: (msg) => warnings.push(msg) }),
		).resolves.toBe(join(venv, "bin", "python"));

		expect(warnings.some((w) => w.includes("agent_a failed to install"))).toBe(true);
		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version.pythonSkills.map((s: { importName: string }) => s.importName)).toEqual(["agent_b"]);
	});

	it("self-heals a recorded skill whose ModuleSpec is missing without rebuilding the venv", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		const missingSpecsFile = join(tempDir, "missing-specs.txt");
		const skillA = createPythonSkill("agent-a");
		const skillB = createPythonSkill("agent-b");
		mkdirSync(join(venv, "bin"), { recursive: true });
		writeFileSync(missingSpecsFile, "agent_b\n");
		writeCompatibleFakePython(python, { missingSpecsFile });
		writeBootstrapVersion(venv, [skillA, skillB]);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.UV_MISSING_SPECS_FILE = missingSpecsFile;

		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(python);

		const logLines = readFileSync(logPath, "utf8").split("\n");
		expect(logLines.some((line) => line.startsWith(`venv ${venv} `))).toBe(false);
		expect(logLines.filter((line) => line.includes(`--editable ${skillA.packagePath}`))).toHaveLength(0);
		expect(logLines.filter((line) => line.includes(`--editable ${skillB.packagePath}`))).toHaveLength(1);

		// Subsequent warm call performs zero uv work now that spec is restored
		const afterHealLog = readFileSync(logPath, "utf8");
		await expect(ensureKernelPython({ pythonSkills: [skillA, skillB] })).resolves.toBe(python);
		expect(readFileSync(logPath, "utf8")).toBe(afterHealLog);
	});

	it.each([
		{ name: "missing .bootstrap-version", writeMarker: false },
		{ name: "stale runtime hash", writeMarker: true },
	])(
		"upgrades a compatible Python 3.11 venv in-place on $name without wiping user packages",
		async ({ writeMarker }) => {
			const logPath = installFakeUv();
			const venv = join(tempDir, "kernel-venv");
			const python = join(venv, "bin", "python");
			const sentinel = join(venv, "lib", "python3.11", "site-packages", "user_pkg_sentinel.py");
			const skillA = createPythonSkill("agent-message");
			mkdirSync(join(venv, "bin"), { recursive: true });
			mkdirSync(join(venv, "lib", "python3.11", "site-packages"), { recursive: true });
			writeCompatibleFakePython(python);
			writeFileSync(sentinel, "USER_PACKAGE = True\n");
			if (writeMarker) {
				writeFileSync(
					join(venv, ".bootstrap-version"),
					`${JSON.stringify({
						schema: 9,
						runtime: "sha256:stale",
						snapshot: "dill",
						extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
						pythonSkills: [],
					})}\n`,
				);
			}
			process.env.PRIME_AGENT_KERNEL_VENV = venv;

			await expect(ensureKernelPython({ pythonSkills: [skillA] })).resolves.toBe(python);

			expect(existsSync(sentinel)).toBe(true);
			const log = readFileSync(logPath, "utf8");
			expect(log).not.toContain(`venv ${venv} `);
			expect(log).toContain("--reinstall-package prime-agent-runtime");
			expect(log).toContain(`--editable ${skillA.packagePath}`);
			const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
			expect(version.runtime).toBe(runtimeIdentity);
			expect(version.pythonSkills.map((s: { importName: string }) => s.importName)).toEqual([skillA.importName]);
		},
	);

	it("falls back to offline local runtime reinstall when online uv pip install fails and extras are present", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		const sentinel = join(venv, "lib", "python3.11", "site-packages", "user_pkg_sentinel.py");
		const existingSkill = createPythonSkill("edit");
		mkdirSync(join(venv, "bin"), { recursive: true });
		mkdirSync(join(venv, "lib", "python3.11", "site-packages"), { recursive: true });
		writeCompatibleFakePython(python);
		writeFileSync(sentinel, "USER_PACKAGE = True\n");
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 9,
				runtime: "sha256:stale",
				snapshot: "dill",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [
					{
						importName: existingSkill.importName,
						packagePath: existingSkill.packagePath,
						pyprojectPath: existingSkill.pyprojectPath,
						pyprojectHash: pyprojectHash(existingSkill.pyprojectPath),
					},
				],
			})}\n`,
		);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.UV_FAIL_ONLINE = "1";

		await expect(ensureKernelPython({ pythonSkills: [existingSkill] })).resolves.toBe(python);

		expect(existsSync(sentinel)).toBe(true);
		const log = readFileSync(logPath, "utf8");
		expect(log).not.toContain(`venv ${venv} `);
		expect(log).toContain("pip install --offline --python");
		expect(log).toContain("--reinstall-package prime-agent-runtime");
		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version.runtime).toBe(runtimeIdentity);
		expect(version.pythonSkills.map((s: { importName: string }) => s.importName)).toEqual([existingSkill.importName]);
	});

	it("preserves a working venv and user packages when in-place upgrade fails offline", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		const sentinel = join(venv, "lib", "python3.11", "site-packages", "user_pkg_sentinel.py");
		mkdirSync(join(venv, "bin"), { recursive: true });
		mkdirSync(join(venv, "lib", "python3.11", "site-packages"), { recursive: true });
		writeCompatibleFakePython(python, { runtimeReady: true });
		writeFileSync(sentinel, "USER_PACKAGE = True\n");
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 9,
				runtime: "sha256:stale",
				snapshot: "dill",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [],
			})}\n`,
		);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.UV_FAIL_ALL_PIP = "1";

		await expect(ensureKernelPython()).rejects.toThrow(/Failed to set up the Python kernel runtime/);

		expect(existsSync(venv)).toBe(true);
		expect(existsSync(sentinel)).toBe(true);
		const log = readFileSync(logPath, "utf8");
		expect(log).not.toContain(`venv ${venv} `);
	});

	it("falls back to full rebuild when a compatible Python 3.11 venv has a broken runtime that fails in-place upgrade", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		mkdirSync(join(venv, "bin"), { recursive: true });
		writeCompatibleFakePython(python, { runtimeReady: false });
		writeBootstrapVersion(venv);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.UV_FAIL_ARG = "--reinstall-package";

		await expect(ensureKernelPython()).resolves.toBe(python);

		const log = readFileSync(logPath, "utf8");
		expect(log).toContain(`venv ${venv} --python 3.11`);
	});

	it("falls back to --offline when editable Python skill sync fails online", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		const skillA = createPythonSkill("edit");
		mkdirSync(join(venv, "bin"), { recursive: true });
		writeCompatibleFakePython(python);
		writeBootstrapVersion(venv, []);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;
		process.env.UV_FAIL_ONLINE = "1";

		await expect(ensureKernelPython({ pythonSkills: [skillA] })).resolves.toBe(python);

		const log = readFileSync(logPath, "utf8");
		expect(log).not.toContain(`venv ${venv} `);
		expect(log).toContain(`pip install --offline --python ${python} --editable ${skillA.packagePath}`);
		const version = JSON.parse(readFileSync(join(venv, ".bootstrap-version"), "utf8"));
		expect(version.pythonSkills.map((s: { importName: string }) => s.importName)).toEqual([skillA.importName]);
	});

	it("rebuilds a legacy schema-4 unhashed pythonSkills marker even on compatible Python 3.11", async () => {
		const logPath = installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		const skill = createPythonSkill("legacy-skill");
		mkdirSync(join(venv, "bin"), { recursive: true });
		writeCompatibleFakePython(python);
		writeFileSync(
			join(venv, ".bootstrap-version"),
			`${JSON.stringify({
				schema: 4,
				runtime: "prime-agent-runtime",
				extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
				pythonSkills: [
					{
						importName: skill.importName,
						packagePath: skill.packagePath,
						pyprojectPath: skill.pyprojectPath,
					},
				],
			})}\n`,
		);
		process.env.PRIME_AGENT_KERNEL_VENV = venv;

		await expect(ensureKernelPython()).resolves.toBe(python);

		const log = readFileSync(logPath, "utf8");
		expect(log).toContain(`venv ${venv} --python 3.11`);
		expect(log).not.toContain("--reinstall-package");
	});

	it("ignores whitespace-only PRIME_AGENT_KERNEL_PYTHON and falls through to managed venv", async () => {
		installFakeUv();
		const venv = join(tempDir, "kernel-venv");
		const python = join(venv, "bin", "python");
		mkdirSync(join(venv, "bin"), { recursive: true });
		writeCompatibleFakePython(python);
		writeBootstrapVersion(venv, []);
		process.env.PRIME_AGENT_KERNEL_VENV = `  ${venv}  `;
		process.env.PRIME_AGENT_KERNEL_PYTHON = "   \t ";

		await expect(ensureKernelPython()).resolves.toBe(python);
	});
});
