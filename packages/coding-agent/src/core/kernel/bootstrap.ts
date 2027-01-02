import { createHash, randomUUID } from "node:crypto";
import { constants, existsSync, readdirSync, readFileSync } from "node:fs";
import { access, mkdir, readdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { stderr, stdin } from "node:process";
import { createInterface } from "node:readline/promises";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { getPackageDir } from "../../config.js";
import { isProcessAlive, spawnHidden } from "../../utils/child-process.js";
import { tryAcquireDirLock } from "../../utils/dir-lock.js";
import type { PythonSkillRuntimeInfo } from "../skills.js";

const BOOTSTRAP_SCHEMA = 9;
const PYTHON_VERSION = "3.11";
const RUNTIME_REQUIREMENT = "prime-agent-runtime";
// Serializes the kernel's user namespace so it can be revived across session
// resume. Internal-only; intentionally not surfaced to the model as an import.
const STATE_SNAPSHOT_REQUIREMENT = "dill";
const DEFAULT_RLM_EXTRA_PACKAGES = [
	{ uvArg: "requests", importName: "requests", promptLabel: "requests" },
	{ uvArg: "httpx", importName: "httpx", promptLabel: "httpx" },
	{ uvArg: "pyyaml", importName: "yaml", promptLabel: "yaml (PyYAML)" },
	{ uvArg: "tomli", importName: "tomli", promptLabel: "tomli" },
	{ uvArg: "python-dotenv", importName: "dotenv", promptLabel: "dotenv (python-dotenv)" },
	{ uvArg: "pandas", importName: "pandas", promptLabel: "pandas" },
	{ uvArg: "numpy", importName: "numpy", promptLabel: "numpy" },
	{ uvArg: "scipy", importName: "scipy", promptLabel: "scipy" },
	{ uvArg: "beautifulsoup4", importName: "bs4", promptLabel: "bs4 (Beautiful Soup)" },
	{ uvArg: "lxml", importName: "lxml", promptLabel: "lxml" },
	{ uvArg: "pydantic", importName: "pydantic", promptLabel: "pydantic" },
	{ uvArg: "tyro", importName: "tyro", promptLabel: "tyro" },
];
export const DEFAULT_RLM_EXTRA_UV_ARGS = DEFAULT_RLM_EXTRA_PACKAGES.map((pkg) => pkg.uvArg);
export const DEFAULT_RLM_EXTRA_IMPORT_NAMES = DEFAULT_RLM_EXTRA_PACKAGES.map((pkg) => pkg.importName);
export const DEFAULT_RLM_EXTRA_IMPORT_LABELS = DEFAULT_RLM_EXTRA_PACKAGES.map((pkg) => pkg.promptLabel);
const WINDOWS_PATHEXT_DEFAULT = [".COM", ".EXE", ".BAT", ".CMD"];
const WINDOWS_SUPPORTED_EXECUTABLE_EXTENSIONS = new Set(
	WINDOWS_PATHEXT_DEFAULT.map((extension) => extension.toLowerCase()),
);

export interface BatchShimInvocation {
	args: string[];
	env: NodeJS.ProcessEnv;
}

/** Build a cmd.exe invocation without embedding user-controlled values in its command string. */
export function buildBatchShimInvocation(
	command: string,
	args: readonly string[],
	baseEnv: NodeJS.ProcessEnv,
	token = randomUUID().replaceAll("-", ""),
): BatchShimInvocation {
	if (!/^[A-Za-z0-9_]+$/.test(token)) {
		throw new Error("Windows batch shim token contains unsupported characters");
	}
	const values = [command, ...args];
	if (values.some((value) => /["\0\r\n]/.test(value))) {
		throw new Error("Windows batch shim paths and arguments cannot contain quotes, NUL, or line breaks");
	}
	const env = { ...baseEnv };
	const variables = values.map((value, index) => {
		if (index > 0 && value === "") {
			return '""';
		}
		const name = `PRIME_AGENT_BATCH_${token}_${index}`;
		env[name] = value;
		return `"%${name}%"`;
	});
	return {
		args: ["/d", "/v:off", "/s", "/c", `"${variables.join(" ")}"`],
		env,
	};
}

const UV_INSTALL_COMMAND_POSIX = "curl -LsSf https://astral.sh/uv/install.sh | sh";
const UV_INSTALL_SCRIPT_WINDOWS = "irm https://astral.sh/uv/install.ps1 | iex";
const UV_INSTALL_COMMAND_WINDOWS = `powershell -NoProfile -ExecutionPolicy Bypass -Command "${UV_INSTALL_SCRIPT_WINDOWS}"`;
/** MCP discovery surface the kernel runtime must expose for /plugins work. */
const REQUIRED_MCP_DISCOVERY_METHODS = [
	"list_plugins",
	"search_plugins",
	"list_connections",
	"search_tools",
	"describe_tool",
];
const REQUIRED_HARNESS_METHODS = [
	"create_memory",
	"update_memory",
	"delete_memory",
	"create_skill",
	"update_skill",
	"delete_skill",
	"create_subagent",
	"update_subagent",
	"delete_subagent",
	"create_prompt_note",
	"update_prompt_note",
	"delete_prompt_note",
	"record_refinement",
];
export const RUNTIME_READY_CHECK = `import inspect; import rlm; from rlm import McpIntegration; import rlm.mcp as mcp; from rlm.harness import HarnessEntry; _harness_methods = ${JSON.stringify(REQUIRED_HARNESS_METHODS)}; assert callable(mcp.list_tools); assert callable(mcp.call_tool); assert all(callable(getattr(mcp, _m, None)) for _m in ${JSON.stringify(REQUIRED_MCP_DISCOVERY_METHODS)}), "rlm.mcp is missing MCP discovery methods (list_plugins, search_plugins, list_connections, search_tools, describe_tool); the kernel venv needs a current prime-agent-runtime"; assert callable(rlm.spawn); assert hasattr(rlm, 'rlm'); assert callable(rlm.rlm.spawn); assert inspect.signature(rlm.spawn).parameters['name'].default is inspect.Parameter.empty; assert not hasattr(rlm, 'run'); assert not hasattr(rlm.rlm, 'run'); assert callable(rlm.host_request); assert callable(rlm.find_models); assert callable(rlm.rlm.find_models); assert callable(rlm.create_session); assert callable(rlm.rlm.create_session); assert callable(rlm.progress_note); assert callable(rlm.rlm.progress_note); assert hasattr(rlm, 'harness'); assert hasattr(rlm, 'get_harness_state'); assert hasattr(rlm.rlm, 'harness'); assert hasattr(rlm.rlm, 'get_harness_state'); assert all(callable(getattr(_harness, _method, None)) for _harness in (rlm.harness, rlm.rlm.harness) for _method in _harness_methods); assert 'reference' in HarnessEntry.__dataclass_fields__; assert 'scope' in HarnessEntry.__dataclass_fields__; assert 'reference' in inspect.signature(rlm.harness.create_skill).parameters; assert 'reference' in inspect.signature(rlm.harness.update_skill).parameters; assert 'global_' in inspect.signature(rlm.harness.create_memory).parameters; assert 'global_' in inspect.signature(rlm.get_harness_state).parameters; assert not hasattr(rlm, 'background'); assert not hasattr(rlm.rlm, 'background'); from rlm.bash import BashHandle, BashResult; assert callable(rlm.bash); assert all(callable(getattr(BashHandle, _m, None)) for _m in ('tail', 'output', 'poll', 'kill')); assert {'exit_code', 'output', 'duration'} <= set(BashResult.__dataclass_fields__); import rlm.repl as _repl; assert callable(_repl.main); assert callable(_repl.emit); assert callable(_repl.host_request); assert callable(_repl.is_active); assert _repl.PROTOCOL_VERSION == 3; assert callable(rlm.emit); assert not hasattr(rlm, 'HOST_COMM_TARGET'); assert not hasattr(mcp, 'install_shutdown_hook')`;
const BOOTSTRAP_VERSION_FILE = ".bootstrap-version";
const BOOTSTRAP_VERSION_TMP_FILE = `${BOOTSTRAP_VERSION_FILE}.tmp`;
const BOOTSTRAP_LOCK_NAME = ".bootstrap.lock";
const BOOTSTRAP_LOCK_RETRY_MS = 100;
// Bounded retry for the atomic marker swap: replacing an existing marker can
// fail while a scanner or editor holds the file open.
const BOOTSTRAP_MARKER_SWAP_ATTEMPTS = 3;
const BOOTSTRAP_MARKER_SWAP_RETRY_MS = 50;
const BOOTSTRAP_LOCK_STALE_WITHOUT_PID_MS = 30_000;

let inFlightEnsureKernelPython: { key: string; promise: Promise<string> } | null = null;

export type KernelPythonSkill = PythonSkillRuntimeInfo;
export type KernelBootstrapProgressHandler = (message: string) => void;

export interface EnsureKernelPythonOptions {
	pythonSkills?: readonly KernelPythonSkill[];
	onProgress?: KernelBootstrapProgressHandler;
}

interface BootstrapPythonSkill {
	importName: string;
	packagePath: string;
	pyprojectPath: string;
	pyprojectHash: string;
}

interface BootstrapVersion {
	schema: number;
	runtime?: string;
	snapshot?: string;
	extraUvArgs?: string[];
	pythonSkills?: BootstrapPythonSkill[];
}

function errorMessage(error: unknown): string {
	return error instanceof Error ? error.message : String(error);
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

async function exists(filePath: string): Promise<boolean> {
	try {
		await access(filePath);
		return true;
	} catch {
		return false;
	}
}

async function isExecutable(filePath: string): Promise<boolean> {
	try {
		await access(filePath, constants.X_OK);
		return true;
	} catch {
		return false;
	}
}

function expandHome(filePath: string): string {
	if (filePath === "~") return os.homedir();
	if (filePath.startsWith("~/") || (process.platform === "win32" && filePath.startsWith("~\\"))) {
		return path.join(os.homedir(), filePath.slice(2));
	}
	return filePath;
}

function fileContentHash(filePath: string): string {
	try {
		return `sha256:${createHash("sha256").update(readFileSync(filePath)).digest("hex")}`;
	} catch {
		return "unreadable";
	}
}

function pythonSkillKey(skill: Pick<BootstrapPythonSkill, "importName" | "packagePath">): string {
	return `${skill.importName}\0${skill.packagePath}`;
}

function normalizePythonSkills(pythonSkills: readonly KernelPythonSkill[] | undefined): BootstrapPythonSkill[] {
	const byKey = new Map<string, BootstrapPythonSkill>();
	const addSkill = (skill: Pick<KernelPythonSkill, "importName" | "packagePath" | "pyprojectPath">): void => {
		const packagePath = path.resolve(skill.packagePath);
		const pyprojectPath = path.resolve(skill.pyprojectPath);
		const key = pythonSkillKey({ importName: skill.importName, packagePath });
		if (byKey.has(key)) {
			return;
		}
		const bootstrapSkill: BootstrapPythonSkill = {
			importName: skill.importName,
			packagePath,
			pyprojectPath,
			pyprojectHash: fileContentHash(pyprojectPath),
		};
		byKey.set(key, bootstrapSkill);
		for (const dependencyName of readPythonSkillDependencyNames(bootstrapSkill)) {
			const siblingDependency = resolveSiblingPythonSkillDependency(bootstrapSkill, dependencyName);
			if (siblingDependency) {
				addSkill(siblingDependency);
			}
		}
	};
	for (const skill of pythonSkills ?? []) {
		addSkill(skill);
	}
	return [...byKey.values()].sort((a, b) => {
		const packageCompare = a.packagePath.localeCompare(b.packagePath);
		if (packageCompare !== 0) return packageCompare;
		return a.importName.localeCompare(b.importName);
	});
}

function readTomlProjectSection(pyprojectPath: string): string | undefined {
	try {
		const text = readFileSync(pyprojectPath, "utf-8");
		const match = text.match(/^\s*\[project\]\s*$/m);
		if (!match || match.index === undefined) {
			return undefined;
		}
		const sectionStart = match.index + match[0].length;
		const rest = text.slice(sectionStart);
		const nextSection = rest.search(/^\s*\[/m);
		return nextSection >= 0 ? rest.slice(0, nextSection) : rest;
	} catch {
		return undefined;
	}
}

function readPythonSkillProjectName(skill: BootstrapPythonSkill): string {
	const projectSection = readTomlProjectSection(skill.pyprojectPath);
	const name = projectSection?.match(/^\s*name\s*=\s*["']([^"']+)["']/m)?.[1];
	return name?.trim() || skill.importName.replaceAll("_", "-");
}

function parseDependencyPackageName(dependency: string): string | undefined {
	const withoutMarker = dependency.split(";")[0]?.trim() ?? "";
	if (!withoutMarker) {
		return undefined;
	}
	const match = withoutMarker.match(/^([A-Za-z0-9_.-]+)/);
	return match?.[1]?.replaceAll("_", "-").toLowerCase();
}

function findTomlArrayEnd(text: string, startIndex: number): number {
	let inQuote: '"' | "'" | undefined;
	let escaped = false;
	for (let index = startIndex; index < text.length; index++) {
		const char = text[index];
		if (inQuote) {
			if (escaped) {
				escaped = false;
				continue;
			}
			if (char === "\\") {
				escaped = true;
				continue;
			}
			if (char === inQuote) {
				inQuote = undefined;
			}
			continue;
		}
		if (char === '"' || char === "'") {
			inQuote = char;
			continue;
		}
		if (char === "]") {
			return index;
		}
	}
	return -1;
}

function readPythonSkillDependencyNames(skill: BootstrapPythonSkill): Set<string> {
	const projectSection = readTomlProjectSection(skill.pyprojectPath);
	if (!projectSection) {
		return new Set();
	}
	const dependenciesStart = projectSection.search(/^\s*dependencies\s*=\s*\[/m);
	if (dependenciesStart < 0) {
		return new Set();
	}
	const arrayStart = projectSection.indexOf("[", dependenciesStart);
	if (arrayStart < 0) {
		return new Set();
	}
	const arrayEnd = findTomlArrayEnd(projectSection, arrayStart + 1);
	if (arrayEnd < 0) {
		return new Set();
	}
	const dependenciesArray = projectSection.slice(arrayStart, arrayEnd + 1);
	const dependencies = new Set<string>();
	const dependencyPattern = /"([^"\\]*(?:\\.[^"\\]*)*)"|'([^'\\]*(?:\\.[^'\\]*)*)'/g;
	for (const match of dependenciesArray.matchAll(dependencyPattern)) {
		const dependency = (match[1] ?? match[2] ?? "").replaceAll('\\"', '"').replaceAll("\\'", "'");
		const name = parseDependencyPackageName(dependency);
		if (name) {
			dependencies.add(name);
		}
	}
	return dependencies;
}

function resolveSiblingPythonSkillDependency(
	skill: BootstrapPythonSkill,
	dependencyName: string,
): BootstrapPythonSkill | undefined {
	const siblingsDir = path.dirname(skill.packagePath);
	for (const entry of readdirSync(siblingsDir, { withFileTypes: true })) {
		if (!entry.isDirectory()) {
			continue;
		}
		const packagePath = path.join(siblingsDir, entry.name);
		const pyprojectPath = path.join(packagePath, "pyproject.toml");
		if (!existsSync(pyprojectPath)) {
			continue;
		}
		const dependency: BootstrapPythonSkill = {
			importName: entry.name.replaceAll("-", "_"),
			packagePath,
			pyprojectPath,
			pyprojectHash: fileContentHash(pyprojectPath),
		};
		if (readPythonSkillProjectName(dependency).replaceAll("_", "-").toLowerCase() === dependencyName) {
			return dependency;
		}
	}
	return undefined;
}

function sortPythonSkillsForInstall(pythonSkills: readonly BootstrapPythonSkill[]): BootstrapPythonSkill[] {
	const byProjectName = new Map<string, BootstrapPythonSkill>();
	const originalIndex = new Map<BootstrapPythonSkill, number>();
	for (const [index, skill] of pythonSkills.entries()) {
		originalIndex.set(skill, index);
		byProjectName.set(readPythonSkillProjectName(skill).replaceAll("_", "-").toLowerCase(), skill);
	}

	const dependenciesBySkill = new Map<BootstrapPythonSkill, BootstrapPythonSkill[]>();
	for (const skill of pythonSkills) {
		dependenciesBySkill.set(
			skill,
			[...readPythonSkillDependencyNames(skill)]
				.map(
					(dependencyName) =>
						byProjectName.get(dependencyName) ?? resolveSiblingPythonSkillDependency(skill, dependencyName),
				)
				.filter((dependency): dependency is BootstrapPythonSkill => Boolean(dependency)),
		);
	}

	const pending = new Set(pythonSkills);
	const sorted: BootstrapPythonSkill[] = [];
	while (pending.size > 0) {
		let progressed = false;
		for (const skill of [...pending].sort((a, b) => (originalIndex.get(a) ?? 0) - (originalIndex.get(b) ?? 0))) {
			const dependencies = dependenciesBySkill.get(skill) ?? [];
			if (dependencies.some((dependency) => pending.has(dependency))) {
				continue;
			}
			sorted.push(skill);
			pending.delete(skill);
			progressed = true;
		}
		if (!progressed) {
			// Cyclic local skill dependencies cannot be topologically ordered; keep a
			// deterministic order and let uv surface the packaging error if needed.
			sorted.push(...[...pending].sort((a, b) => a.packagePath.localeCompare(b.packagePath)));
			break;
		}
	}
	return sorted;
}

function formatPythonSkillInstallArgs(skill: BootstrapPythonSkill): string[] {
	return ["--editable", skill.packagePath];
}

function trimmedEnv(name: string): string | undefined {
	const value = process.env[name]?.trim();
	return value ? value : undefined;
}

function ensureKernelPythonKey(pythonSkills: readonly BootstrapPythonSkill[]): string {
	return [
		trimmedEnv("PRIME_AGENT_KERNEL_PYTHON") ?? "",
		trimmedEnv("PRIME_AGENT_KERNEL_VENV") ?? "",
		process.env.HOME ?? "",
		process.env.USERPROFILE ?? "",
		process.env.XDG_DATA_HOME ?? "",
		JSON.stringify(pythonSkills),
	].join("\0");
}

export function getKernelVenvDir(): string {
	const override = trimmedEnv("PRIME_AGENT_KERNEL_VENV");
	if (override) return path.resolve(expandHome(override));
	return path.join(os.homedir(), ".prime", "agent", "kernel-venv");
}

function getXdgKernelVenvDir(): string {
	const xdgDataHome = trimmedEnv("XDG_DATA_HOME");
	const dataHome = xdgDataHome ? path.resolve(expandHome(xdgDataHome)) : path.join(os.homedir(), ".local", "share");
	return path.join(dataHome, "prime", "agent", "kernel-venv");
}

async function resolveWritableKernelVenvDir(): Promise<string> {
	const primary = getKernelVenvDir();
	try {
		await mkdir(path.dirname(primary), { recursive: true });
		return primary;
	} catch (primaryError) {
		if (trimmedEnv("PRIME_AGENT_KERNEL_VENV")) {
			throw new Error(`couldn't create kernel venv parent directory for ${primary}: ${errorMessage(primaryError)}`);
		}

		const fallback = getXdgKernelVenvDir();
		try {
			await mkdir(path.dirname(fallback), { recursive: true });
			return fallback;
		} catch (fallbackError) {
			throw new Error(
				`couldn't create kernel venv directory at ${primary} or ${fallback}; set PRIME_AGENT_KERNEL_PYTHON to a python with a current prime-agent-runtime installed. ${errorMessage(fallbackError)}`,
			);
		}
	}
}

function isBatchShim(command: string): boolean {
	return process.platform === "win32" && /\.(cmd|bat)$/i.test(command);
}

const COMPATIBLE_PYTHON_CHECK = "import sys; assert sys.version_info >= (3, 11)";
const MISSING_SKILL_SPECS_SCRIPT =
	"import importlib.util as u, json, sys; print(json.dumps([n for n in sys.argv[1:] if not (n and all(n.split('.')) and all((s := u.find_spec('.'.join(n.split('.')[:i+1]))) is not None and (i + 1 == len(n.split('.')) or s.submodule_search_locations is not None) for i in range(len(n.split('.')))))]))";

function runProcess(
	command: string,
	args: string[],
	options: { stdio?: "ignore" | "inherit"; captureStdout?: boolean } = {},
): Promise<string> {
	return new Promise((resolve, reject) => {
		// CPython must read UTF-8 .pth files even under a Windows legacy code page.
		const env = { ...process.env, ...(process.platform === "win32" ? { PYTHONUTF8: "1" } : {}) };
		const batch = isBatchShim(command) ? buildBatchShimInvocation(command, args, env) : undefined;
		const child = spawnHidden(batch ? (process.env.ComSpec ?? "cmd.exe") : command, batch?.args ?? args, {
			env: batch?.env ?? env,
			stdio: options.captureStdout ? ["ignore", "pipe", "ignore"] : (options.stdio ?? "ignore"),
			...(batch ? { windowsVerbatimArguments: true } : {}),
		});
		let stdout = "";
		if (options.captureStdout && child.stdout) {
			child.stdout.setEncoding("utf8");
			child.stdout.on("data", (chunk: string) => {
				stdout += chunk;
			});
		}
		child.on("error", reject);
		// Wait for `close` when capturing stdout over a pipe so buffered output
		// finishes flushing before resolving (on Windows `exit` often precedes pipe drain).
		child.on(options.captureStdout ? "close" : "exit", (code, signal) => {
			if (code === 0) {
				resolve(stdout);
				return;
			}
			const reason = signal ? `signal ${signal}` : `exit code ${code}`;
			reject(new Error(`${command} ${args.join(" ")} failed with ${reason}`));
		});
	});
}

async function run(command: string, args: string[], options: { stdio?: "ignore" | "inherit" } = {}): Promise<void> {
	await runProcess(command, args, options);
}

async function pythonImports(python: string, moduleName: string): Promise<boolean> {
	try {
		await run(python, ["-c", `import ${moduleName}`], { stdio: "ignore" });
		return true;
	} catch {
		return false;
	}
}

function buildRuntimeReadyCheck(requiredSkillImportNames: readonly string[]): string {
	if (requiredSkillImportNames.length === 0) return RUNTIME_READY_CHECK;
	return `${RUNTIME_READY_CHECK}; import importlib.util as _iu; assert all(_iu.find_spec(_n) is not None for _n in ${JSON.stringify(requiredSkillImportNames)})`;
}

async function hasPrimeAgentRuntime(
	python: string,
	requiredSkillImportNames: readonly string[] = [],
): Promise<boolean> {
	try {
		await run(python, ["-c", buildRuntimeReadyCheck(requiredSkillImportNames)], { stdio: "ignore" });
		return true;
	} catch {
		return false;
	}
}

async function isCompatibleVenvPython(python: string): Promise<boolean> {
	if (!existsSync(python)) return false;
	try {
		await run(python, ["-c", COMPATIBLE_PYTHON_CHECK], { stdio: "ignore" });
		return true;
	} catch {
		return false;
	}
}

async function missingSkillSpecNames(python: string, importNames: readonly string[]): Promise<Set<string> | null> {
	if (importNames.length === 0) return new Set();
	try {
		const output = await runProcess(python, ["-c", MISSING_SKILL_SPECS_SCRIPT, ...importNames], {
			captureStdout: true,
		});
		const parsed: unknown = JSON.parse(output.trim());
		if (Array.isArray(parsed) && parsed.every((item): item is string => typeof item === "string")) {
			return new Set(parsed);
		}
	} catch {
		// Fall back cleanly when a test shim or non-JSON probe cannot report individual specs.
	}
	return null;
}

async function hasBaseRuntimeDeps(python: string): Promise<boolean> {
	if (!(await pythonImports(python, STATE_SNAPSHOT_REQUIREMENT))) return false;
	return (await missingRlmExtraImportLabels(python)).length === 0;
}

async function missingRlmExtraImportLabels(python: string): Promise<string[]> {
	const missing: string[] = [];
	for (const pkg of DEFAULT_RLM_EXTRA_PACKAGES) {
		if (!(await pythonImports(python, pkg.importName))) {
			missing.push(pkg.promptLabel);
		}
	}
	return missing;
}

async function missingPythonSkillImportLabels(
	python: string,
	pythonSkills: readonly KernelPythonSkill[],
): Promise<string[]> {
	const missing: string[] = [];
	for (const skill of pythonSkills) {
		if (!(await pythonImports(python, skill.importName))) {
			missing.push(`${skill.name} (${skill.importName})`);
		}
	}
	return missing;
}

function reportProgress(options: EnsureKernelPythonOptions, message: string): void {
	if (options.onProgress) {
		options.onProgress(message);
		return;
	}
	process.stderr.write(`${message}\n`);
}

function bootstrapLockDir(venv: string): string {
	return path.join(path.dirname(venv), `${path.basename(venv)}${BOOTSTRAP_LOCK_NAME}`);
}

async function lockMissingPidIsStale(lockDir: string): Promise<boolean> {
	try {
		const lockStat = await stat(lockDir);
		return Date.now() - lockStat.mtimeMs > BOOTSTRAP_LOCK_STALE_WITHOUT_PID_MS;
	} catch {
		return false;
	}
}

async function acquireBootstrapLock(venv: string): Promise<() => Promise<void>> {
	const lockDir = bootstrapLockDir(venv);
	await mkdir(path.dirname(lockDir), { recursive: true });

	for (;;) {
		const attempt = await tryAcquireDirLock(lockDir, async (ownerPid) =>
			ownerPid === undefined ? !(await lockMissingPidIsStale(lockDir)) : isProcessAlive(ownerPid),
		);
		if (attempt === "acquired") {
			return () => rm(lockDir, { recursive: true, force: true });
		}
		if (attempt === "held") {
			await sleep(BOOTSTRAP_LOCK_RETRY_MS);
		}
	}
}

/** Try a bare command followed by supported PATHEXT extensions in the configured order. */
export function windowsExecutableCandidates(name: string, pathext: string | undefined): string[] {
	const extensions = (pathext ?? "")
		.split(";")
		.map((ext) => ext.trim().toLowerCase())
		.filter((ext) => WINDOWS_SUPPORTED_EXECUTABLE_EXTENSIONS.has(ext));
	const lowerName = name.toLowerCase();
	if (WINDOWS_PATHEXT_DEFAULT.some((ext) => lowerName.endsWith(ext.toLowerCase()))) {
		return [name];
	}
	const seen = new Set<string>([name.toLowerCase()]);
	const candidates = [name];
	for (const ext of extensions.length > 0 ? extensions : WINDOWS_PATHEXT_DEFAULT) {
		const candidate = `${name}${ext}`;
		if (seen.has(candidate.toLowerCase())) continue;
		seen.add(candidate.toLowerCase());
		candidates.push(candidate);
	}
	return candidates;
}

function readEnvValue(
	env: NodeJS.ProcessEnv,
	name: string,
	platform: NodeJS.Platform = process.platform,
): string | undefined {
	if (env[name] !== undefined) return env[name];
	if (platform === "win32") {
		const lower = name.toLowerCase();
		const matchedKey = Object.keys(env).find((key) => key.toLowerCase() === lower);
		if (matchedKey) return env[matchedKey];
	}
	return undefined;
}

/** Split PATH entries and strip surrounding double quotes on Windows (e.g. `"C:\Program Files\uv"`). */
export function parsePathEntries(
	pathValue: string | undefined,
	platform: NodeJS.Platform = process.platform,
): string[] {
	if (!pathValue) return [];
	const delimiter = platform === "win32" ? ";" : ":";
	const entries: string[] = [];
	for (const rawEntry of pathValue.split(delimiter)) {
		let entry = platform === "win32" ? rawEntry.trim() : rawEntry;
		if (platform === "win32") {
			while (entry.length >= 2 && entry.startsWith('"') && entry.endsWith('"')) {
				entry = entry.slice(1, -1);
			}
		}
		if (entry) entries.push(entry);
	}
	return entries;
}

export function getUvInstallCommand(platform: NodeJS.Platform = process.platform): string {
	return platform === "win32" ? UV_INSTALL_COMMAND_WINDOWS : UV_INSTALL_COMMAND_POSIX;
}

function resolveUvHomeDir(platform: NodeJS.Platform = process.platform): string {
	if (platform === "win32") {
		const userProfile = readEnvValue(process.env, "USERPROFILE", platform)?.trim();
		if (userProfile) return userProfile;
	}
	return os.homedir();
}

export function defaultUvCandidatePaths(
	homeDir: string = resolveUvHomeDir(),
	platform: NodeJS.Platform = process.platform,
): string[] {
	const binName = platform === "win32" ? "uv.exe" : "uv";
	return [path.join(homeDir, ".local", "bin", binName), path.join(homeDir, ".cargo", "bin", binName)];
}

async function findExecutable(name: string): Promise<string | null> {
	const pathValue = readEnvValue(process.env, "PATH");
	if (!pathValue) return null;
	const pathext = readEnvValue(process.env, "PATHEXT");
	const candidates = process.platform === "win32" ? windowsExecutableCandidates(name, pathext) : [name];
	for (const dir of parsePathEntries(pathValue)) {
		for (const candidate of candidates) {
			const fullPath = path.join(dir, candidate);
			if (await isExecutable(fullPath)) return fullPath;
		}
	}
	return null;
}

async function findDefaultUv(): Promise<string | null> {
	for (const candidate of defaultUvCandidatePaths()) {
		if (await isExecutable(candidate)) return candidate;
	}
	return null;
}

async function ensureUv(options: EnsureKernelPythonOptions): Promise<string> {
	const fromPath = await findExecutable("uv");
	if (fromPath) return fromPath;

	const fromDefault = await findDefaultUv();
	if (fromDefault) return fromDefault;

	const isWin32 = process.platform === "win32";
	const installCommand = getUvInstallCommand();
	const shouldInstallUv =
		process.env.PRIME_AGENT_INSTALL_UV === "1" || (!options.onProgress && (await confirmUvInstall()));
	if (!shouldInstallUv) {
		throw new Error(
			`uv is required to set up the Python kernel. Install uv yourself: ${installCommand}, ` +
				"or set PRIME_AGENT_INSTALL_UV=1 to let prime-agent run that installer.",
		);
	}

	reportProgress(options, "› installing uv (one-time)…");
	const stdio = options.onProgress ? "ignore" : "inherit";
	try {
		if (isWin32) {
			await run(
				"powershell.exe",
				["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", UV_INSTALL_SCRIPT_WINDOWS],
				{ stdio },
			);
		} else {
			await run("sh", ["-c", UV_INSTALL_COMMAND_POSIX], { stdio });
		}
	} catch (error) {
		throw new Error(
			`couldn't install uv from astral.sh; install it yourself: ${installCommand}, then re-run prime-agent. ${errorMessage(error)}`,
		);
	}

	const installedDefault = await findDefaultUv();
	if (installedDefault) return installedDefault;
	const installedFromPath = await findExecutable("uv");
	if (installedFromPath) return installedFromPath;
	const expectedLocations = isWin32
		? "%USERPROFILE%\\.local\\bin\\uv.exe or %USERPROFILE%\\.cargo\\bin\\uv.exe"
		: "~/.local/bin/uv or ~/.cargo/bin/uv";
	throw new Error(`uv install completed but binary not found at ${expectedLocations}`);
}

async function confirmUvInstall(): Promise<boolean> {
	if (process.env.PRIME_AGENT_INSTALL_UV === "0") return false;
	if (!stdin.isTTY || !stderr.isTTY) return false;

	const rl = createInterface({ input: stdin, output: stderr });
	try {
		const answer = (await rl.question("Prime Agent needs uv to set up Python. Install uv from astral.sh now? [Y/n] "))
			.trim()
			.toLowerCase();
		return answer !== "n" && answer !== "no";
	} finally {
		rl.close();
	}
}

async function readBootstrapVersion(venv: string): Promise<BootstrapVersion | null> {
	try {
		const raw = await readFile(path.join(venv, BOOTSTRAP_VERSION_FILE), "utf8");
		const parsed: unknown = JSON.parse(raw);
		if (!isRecord(parsed) || typeof parsed.schema !== "number") return null;
		if (parsed.schema !== BOOTSTRAP_SCHEMA) {
			return { schema: parsed.schema };
		}
		const extraUvArgs =
			Array.isArray(parsed.extraUvArgs) &&
			parsed.extraUvArgs.every((v: unknown): v is string => typeof v === "string")
				? (parsed.extraUvArgs as string[])
				: undefined;
		let pythonSkills: BootstrapPythonSkill[] | undefined;
		if (Array.isArray(parsed.pythonSkills)) {
			if (
				!parsed.pythonSkills.every((v: unknown): v is BootstrapPythonSkill => {
					if (!isRecord(v)) return false;
					return (
						typeof v.importName === "string" &&
						typeof v.packagePath === "string" &&
						typeof v.pyprojectPath === "string" &&
						typeof v.pyprojectHash === "string"
					);
				})
			) {
				return null;
			}
			pythonSkills = parsed.pythonSkills as BootstrapPythonSkill[];
		}
		return {
			schema: parsed.schema,
			runtime: typeof parsed.runtime === "string" ? parsed.runtime : undefined,
			snapshot: typeof parsed.snapshot === "string" ? parsed.snapshot : undefined,
			extraUvArgs,
			pythonSkills,
		};
	} catch {
		return null;
	}
}

function extraUvArgsMatch(a: string[] | undefined, b: string[] | undefined): boolean {
	if (a === b) return true;
	if (!a || !b) return false;
	if (a.length !== b.length) return false;
	return a.every((v, i) => v === b[i]);
}

function pathsEqual(a: string, b: string): boolean {
	return process.platform === "win32" ? a.toLowerCase() === b.toLowerCase() : a === b;
}

function pythonSkillEqual(a: BootstrapPythonSkill | undefined, b: BootstrapPythonSkill): boolean {
	return (
		a !== undefined &&
		a.importName === b.importName &&
		pathsEqual(a.packagePath, b.packagePath) &&
		pathsEqual(a.pyprojectPath, b.pyprojectPath) &&
		a.pyprojectHash === b.pyprojectHash
	);
}

// Subset match keyed by importName: a venv carrying extra skills (e.g. root's
// `refine` or another workspace's local skill) already satisfies a smaller caller.
function pythonSkillsMatch(a: BootstrapPythonSkill[] | undefined, b: readonly BootstrapPythonSkill[]): boolean {
	const recorded = new Map((a ?? []).map((skill) => [skill.importName, skill]));
	return b.every((skill) => pythonSkillEqual(recorded.get(skill.importName), skill));
}

function bootstrapVersionCurrent(
	version: BootstrapVersion | null,
	runtimeIdentity: string,
	pythonSkills: readonly BootstrapPythonSkill[],
): boolean {
	return (
		version !== null &&
		bootstrapBaseVersionCurrent(version, runtimeIdentity) &&
		pythonSkillsMatch(version.pythonSkills, pythonSkills)
	);
}

function bootstrapBaseVersionCurrent(version: BootstrapVersion | null, runtimeIdentity: string): boolean {
	return (
		version?.schema === BOOTSTRAP_SCHEMA &&
		version.runtime === runtimeIdentity &&
		version.snapshot === STATE_SNAPSHOT_REQUIREMENT &&
		extraUvArgsMatch(version.extraUvArgs, DEFAULT_RLM_EXTRA_UV_ARGS)
	);
}

async function writeBootstrapVersion(
	venv: string,
	runtimeIdentity: string,
	pythonSkills: readonly BootstrapPythonSkill[],
): Promise<void> {
	const version: BootstrapVersion = {
		schema: BOOTSTRAP_SCHEMA,
		runtime: runtimeIdentity,
		snapshot: STATE_SNAPSHOT_REQUIREMENT,
		extraUvArgs: DEFAULT_RLM_EXTRA_UV_ARGS,
		pythonSkills: [...pythonSkills],
	};
	const filePath = path.join(venv, BOOTSTRAP_VERSION_FILE);
	const tmpPath = path.join(venv, BOOTSTRAP_VERSION_TMP_FILE);
	const serialized = `${JSON.stringify(version)}\n`;
	// Write-then-rename is atomic: a kill mid-write can never leave a partial
	// marker, which would read as absent and force a rebuild. Replacing an
	// existing marker can fail transiently while another process holds it, so
	// retry the swap. A marker that stays unwritten is only stale: the next
	// startup re-syncs skills, whereas an in-place overwrite truncated by a
	// failure or a kill would read as absent and rebuild the whole venv.
	let lastError: unknown;
	for (let attempt = 1; attempt <= BOOTSTRAP_MARKER_SWAP_ATTEMPTS; attempt += 1) {
		try {
			await writeFile(tmpPath, serialized, "utf8");
			await rename(tmpPath, filePath);
			return;
		} catch (error) {
			lastError = error;
			// Retry below; the previous marker is still intact.
		}
		if (attempt < BOOTSTRAP_MARKER_SWAP_ATTEMPTS) await sleep(BOOTSTRAP_MARKER_SWAP_RETRY_MS);
	}
	// Give up without overwriting the marker in place: a write truncated there
	// by a failure or a kill reads as absent and forces a full venv rebuild,
	// while the untouched previous marker stays valid. The failure still
	// surfaces: a marker this process cannot write is one the next startup
	// cannot trust.
	await rm(tmpPath, { force: true }).catch(() => undefined);
	throw lastError;
}

// Cumulative marker write keyed by importName: preserves unrelated skills
// already recorded on disk, supersedes moved/updated skill paths without
// duplicates, and removes any skills that failed to install during this sync.
async function writeMergedBootstrapVersion(
	venv: string,
	runtimeIdentity: string,
	pythonSkills: readonly BootstrapPythonSkill[],
	removedImportNames: Iterable<string> = [],
): Promise<void> {
	const version = await readBootstrapVersion(venv);
	const merged = new Map((version?.pythonSkills ?? []).map((skill) => [skill.importName, skill]));
	for (const importName of removedImportNames) {
		merged.delete(importName);
	}
	for (const skill of pythonSkills) {
		merged.set(skill.importName, skill);
	}
	await writeBootstrapVersion(venv, runtimeIdentity, [...merged.values()]);
}

function runtimeCandidateDirs(): string[] {
	const moduleDir = path.dirname(fileURLToPath(import.meta.url));
	// Compiled executables use a flat sidecar layout; Node packages keep sources in dist/.
	// Resolve both from the physical package directory, outside Bun's virtual filesystem.
	return [
		path.join(getPackageDir(), "prime-agent-runtime"),
		path.join(getPackageDir(), "dist", "prime-agent-runtime"),
		path.resolve(moduleDir, "..", "..", "prime-agent-runtime"),
		path.resolve(moduleDir, "..", "..", "..", "..", "..", "prime-agent-runtime"),
	];
}

async function resolveRuntimeSourceDir(): Promise<string | null> {
	for (const candidate of runtimeCandidateDirs()) {
		if (await exists(path.join(candidate, "pyproject.toml"))) {
			return candidate;
		}
	}
	return null;
}

// Identity of the runtime to be installed. For a local source checkout this is a
// content hash of every rlm/*.py file plus pyproject.toml, so any runtime code or
// dependency change invalidates an existing venv automatically. Falls back to the
// bare package name when the runtime resolves to a registry install (no local source).
export async function resolveRuntimeIdentity(): Promise<string> {
	const sourceDir = await resolveRuntimeSourceDir();
	if (!sourceDir) return RUNTIME_REQUIREMENT;
	return hashRuntimeSource(sourceDir);
}

// Throws if the local source can't be read. A failure here must surface rather than
// fall back to RUNTIME_REQUIREMENT: that constant is the registry-install identity, and
// recording it for a local checkout would permanently mask later source changes.
async function hashRuntimeSource(sourceDir: string): Promise<string> {
	const rlmDir = path.join(sourceDir, "src", "rlm");
	const files: string[] = [path.join(sourceDir, "pyproject.toml")];
	async function collect(dir: string): Promise<void> {
		const entries = await readdir(dir, { withFileTypes: true });
		for (const entry of entries) {
			const full = path.join(dir, entry.name);
			if (entry.isDirectory()) {
				await collect(full);
			} else if (entry.isFile() && entry.name.endsWith(".py")) {
				files.push(full);
			}
		}
	}
	await collect(rlmDir);
	files.sort();
	const hash = createHash("sha256");
	for (const file of files) {
		hash.update(path.relative(sourceDir, file));
		hash.update("\0");
		hash.update(await readFile(file));
		hash.update("\0");
	}
	return `sha256:${hash.digest("hex")}`;
}

export function kernelVenvPython(venv: string, platform: NodeJS.Platform = process.platform): string {
	return platform === "win32" ? path.join(venv, "Scripts", "python.exe") : path.join(venv, "bin", "python");
}

async function bootstrapVenv(
	uv: string,
	venv: string,
	pythonSkills: readonly BootstrapPythonSkill[],
	options: EnsureKernelPythonOptions,
): Promise<void> {
	await mkdir(path.dirname(venv), { recursive: true });
	const python = kernelVenvPython(venv);
	const sourceDir = await resolveRuntimeSourceDir();
	const runtimeRequirement = sourceDir ?? RUNTIME_REQUIREMENT;
	const runtimeIdentity = await resolveRuntimeIdentity();

	await run(uv, ["python", "install", PYTHON_VERSION]);
	// Nothing invokes the venv's own pip; every kernel-venv package is installed
	// through `uv pip install --python`, so the venv is created unseeded.
	await run(uv, ["venv", venv, "--python", PYTHON_VERSION]);
	await run(uv, [
		"pip",
		"install",
		"--python",
		python,
		runtimeRequirement,
		STATE_SNAPSHOT_REQUIREMENT,
		...DEFAULT_RLM_EXTRA_UV_ARGS,
	]);
	// Land the base marker before the skill sync: a session killed mid-sync
	// must leave the next one on the skills-only path instead of wiping the
	// venv and re-paying the runtime install.
	await writeBootstrapVersion(venv, runtimeIdentity, []);
	if (pythonSkills.length > 0) {
		await syncPythonSkills(uv, venv, python, runtimeIdentity, pythonSkills, options);
	}
}

async function resolveForceReinstallSkills(
	python: string,
	recordedSkills: readonly BootstrapPythonSkill[] | undefined,
	requestedSkills: readonly BootstrapPythonSkill[],
	markerCurrent: boolean,
): Promise<Set<string>> {
	const recorded = new Map((recordedSkills ?? []).map((skill) => [skill.importName, skill]));
	const probeNames = markerCurrent
		? requestedSkills.map((skill) => skill.importName)
		: requestedSkills
				.filter((skill) => pythonSkillEqual(recorded.get(skill.importName), skill))
				.map((skill) => skill.importName);
	if (probeNames.length === 0) return new Set();
	const missing = await missingSkillSpecNames(python, probeNames);
	return missing ?? (markerCurrent ? new Set(probeNames) : new Set());
}

async function upgradeVenvBaseInPlace(
	venv: string,
	python: string,
	runtimeIdentity: string,
	existingVersion: BootstrapVersion | null,
	pythonSkills: readonly BootstrapPythonSkill[],
	options: EnsureKernelPythonOptions,
): Promise<boolean> {
	const uv = await ensureUv(options);
	const sourceDir = await resolveRuntimeSourceDir();
	const runtimeRequirement = sourceDir ?? RUNTIME_REQUIREMENT;

	reportProgress(options, "› updating python kernel runtime…");
	try {
		await run(uv, [
			"pip",
			"install",
			"--python",
			python,
			"--reinstall-package",
			RUNTIME_REQUIREMENT,
			runtimeRequirement,
			STATE_SNAPSHOT_REQUIREMENT,
			...DEFAULT_RLM_EXTRA_UV_ARGS,
		]);
	} catch (onlineError) {
		if (sourceDir && (await hasBaseRuntimeDeps(python))) {
			try {
				await run(uv, [
					"pip",
					"install",
					"--offline",
					"--python",
					python,
					"--reinstall-package",
					RUNTIME_REQUIREMENT,
					sourceDir,
				]);
			} catch (offlineError) {
				// Never wipe a still-working venv (and its user packages) on offline/network errors.
				if (await hasPrimeAgentRuntime(python)) throw offlineError;
				return false;
			}
		} else {
			if (await hasPrimeAgentRuntime(python)) throw onlineError;
			return false;
		}
	}

	if (!(await hasPrimeAgentRuntime(python))) return false;

	const preservedSkills =
		existingVersion?.schema === BOOTSTRAP_SCHEMA && Array.isArray(existingVersion.pythonSkills)
			? existingVersion.pythonSkills
			: [];
	await writeBootstrapVersion(venv, runtimeIdentity, preservedSkills);

	if (pythonSkills.length > 0) {
		const forceReinstallNames = await resolveForceReinstallSkills(python, preservedSkills, pythonSkills, false);
		await syncPythonSkills(uv, venv, python, runtimeIdentity, pythonSkills, options, forceReinstallNames);
	}
	return true;
}

async function syncPythonSkills(
	uv: string,
	venv: string,
	python: string,
	runtimeIdentity: string,
	pythonSkills: readonly BootstrapPythonSkill[],
	options: EnsureKernelPythonOptions,
	forceReinstallNames: ReadonlySet<string> = new Set(),
): Promise<void> {
	const version = await readBootstrapVersion(venv);
	const installedPythonSkills: BootstrapPythonSkill[] = [];
	const failedImportNames = new Set<string>();
	let markerDirty = false;
	const currentPythonSkills = new Map((version?.pythonSkills ?? []).map((skill) => [skill.importName, skill]));
	const pythonSkillsByProjectName = new Map(
		pythonSkills.map((skill) => [readPythonSkillProjectName(skill).replaceAll("_", "-").toLowerCase(), skill]),
	);
	const dependenciesBySkill = new Map(
		pythonSkills.map((skill) => [
			skill,
			[...readPythonSkillDependencyNames(skill)]
				.map(
					(dependencyName) =>
						pythonSkillsByProjectName.get(dependencyName) ??
						resolveSiblingPythonSkillDependency(skill, dependencyName),
				)
				.filter((dependency): dependency is BootstrapPythonSkill => Boolean(dependency)),
		]),
	);

	for (const skill of sortPythonSkillsForInstall(pythonSkills)) {
		const existingSkill = currentPythonSkills.get(skill.importName);
		if (!forceReinstallNames.has(skill.importName) && pythonSkillEqual(existingSkill, skill)) {
			installedPythonSkills.push(skill);
			continue;
		}

		const localDependencies = dependenciesBySkill.get(skill) ?? [];
		const localDependencyArgs = localDependencies
			.filter((dependency) => {
				const installedDependency = currentPythonSkills.get(dependency.importName);
				const installedThisSync = installedPythonSkills.some((installed) =>
					pythonSkillEqual(installed, dependency),
				);
				return !(
					installedThisSync ||
					(!forceReinstallNames.has(dependency.importName) && pythonSkillEqual(installedDependency, dependency))
				);
			})
			.flatMap(formatPythonSkillInstallArgs);

		const editableArgs = [...formatPythonSkillInstallArgs(skill), ...localDependencyArgs];
		try {
			await run(uv, ["pip", "install", "--python", python, ...editableArgs]);
		} catch (onlineError) {
			try {
				await run(uv, ["pip", "install", "--offline", "--python", python, ...editableArgs]);
			} catch {
				failedImportNames.add(skill.importName);
				markerDirty = true;
				reportProgress(
					options,
					`Warning: Python skill ${skill.importName} failed to install and will be unavailable: ${errorMessage(onlineError)}`,
				);
				continue;
			}
		}
		failedImportNames.delete(skill.importName);
		for (const dependency of localDependencies) {
			failedImportNames.delete(dependency.importName);
		}
		installedPythonSkills.push(
			skill,
			...localDependencies.filter((dependency) => !installedPythonSkills.includes(dependency)),
		);
		// Persist cumulatively after every completed install so a killed session
		// resumes at the next missing skill while preserving unrelated skills
		// (e.g. root's `refine` or another workspace's local skills).
		await writeMergedBootstrapVersion(venv, runtimeIdentity, installedPythonSkills, failedImportNames);
		markerDirty = false;
	}
	if (markerDirty) {
		await writeMergedBootstrapVersion(venv, runtimeIdentity, installedPythonSkills, failedImportNames);
	}
}

async function kernelBaseReady(python: string, venv: string, runtimeIdentity: string): Promise<boolean> {
	return (
		bootstrapBaseVersionCurrent(await readBootstrapVersion(venv), runtimeIdentity) &&
		(await hasPrimeAgentRuntime(python))
	);
}

async function kernelReady(
	python: string,
	venv: string,
	runtimeIdentity: string,
	pythonSkills: readonly BootstrapPythonSkill[],
): Promise<boolean> {
	return (
		bootstrapVersionCurrent(await readBootstrapVersion(venv), runtimeIdentity, pythonSkills) &&
		(await hasPrimeAgentRuntime(
			python,
			pythonSkills.map((skill) => skill.importName),
		))
	);
}

function formatBootstrapFailure(error: unknown): Error {
	return new Error(
		`Failed to set up the Python kernel runtime. ${errorMessage(error)}\n` +
			"First-time setup needs internet to install uv, Python, prime-agent-runtime, and default Python packages; once set up, prime-agent runs offline. " +
			"An interrupted runtime upgrade needs network once more, so re-run this while online. " +
			"Set PRIME_AGENT_KERNEL_PYTHON to a Python with a current prime-agent-runtime and default Python packages installed to skip auto-bootstrap.",
	);
}

async function ensureKernelPythonUncached(
	options: EnsureKernelPythonOptions,
	pythonSkills: readonly BootstrapPythonSkill[],
): Promise<string> {
	const override = trimmedEnv("PRIME_AGENT_KERNEL_PYTHON");
	if (override) {
		const python = path.resolve(expandHome(override));
		if (isBatchShim(python)) {
			throw new Error(
				`PRIME_AGENT_KERNEL_PYTHON must point directly to a Python executable, not a Windows batch shim: ${python}`,
			);
		}
		const missing: string[] = [];
		if (!(await hasPrimeAgentRuntime(python))) {
			missing.push(
				"a current prime-agent-runtime with callable rlm.spawn, rlm.create_session, rlm.host_request, rlm.progress_note, and explicit harness CRUD methods",
			);
		}
		if (missing.length === 0) {
			const missingExtraImports = await missingRlmExtraImportLabels(python);
			if (missingExtraImports.length > 0) {
				missing.push(`default Python packages (${missingExtraImports.join(", ")})`);
			}
		}
		if (missing.length === 0 && pythonSkills.length > 0) {
			const missingPythonSkills = await missingPythonSkillImportLabels(python, options.pythonSkills ?? []);
			if (missingPythonSkills.length > 0) {
				reportProgress(
					options,
					`Warning: Python skills unavailable in PRIME_AGENT_KERNEL_PYTHON and will be disabled: ${missingPythonSkills.join(", ")}`,
				);
			}
		}
		if (missing.length === 0) return python;
		throw new Error(`PRIME_AGENT_KERNEL_PYTHON points to a Python missing ${missing.join(" and ")}: ${python}`);
	}

	const venv = await resolveWritableKernelVenvDir();
	const python = kernelVenvPython(venv);
	const runtimeIdentity = await resolveRuntimeIdentity();
	// No-skill callers (postinstall, runtime-bootstrap, bootstrap-cli) never sync skills;
	// letting them reach syncPythonSkills would rewrite the marker with an empty list,
	// wiping the recorded skills and forcing the next real session to re-sync every
	// skill. They only need the base kernel to be ready.
	const readyForCaller = async (): Promise<boolean> =>
		pythonSkills.length === 0
			? kernelBaseReady(python, venv, runtimeIdentity)
			: kernelReady(python, venv, runtimeIdentity, pythonSkills);
	if (await readyForCaller()) return python;

	const releaseLock = await acquireBootstrapLock(venv);
	try {
		if (await readyForCaller()) return python;
		if (pythonSkills.length > 0 && (await kernelBaseReady(python, venv, runtimeIdentity))) {
			const version = await readBootstrapVersion(venv);
			const forceReinstallNames = await resolveForceReinstallSkills(
				python,
				version?.pythonSkills,
				pythonSkills,
				bootstrapVersionCurrent(version, runtimeIdentity, pythonSkills),
			);
			await syncPythonSkills(
				await ensureUv(options),
				venv,
				python,
				runtimeIdentity,
				pythonSkills,
				options,
				forceReinstallNames,
			);
			return python;
		}

		const existingVersion = await readBootstrapVersion(venv);
		const canUpgradeInPlace =
			(existingVersion === null || existingVersion.schema === BOOTSTRAP_SCHEMA) &&
			(await isCompatibleVenvPython(python));
		if (
			canUpgradeInPlace &&
			(await upgradeVenvBaseInPlace(venv, python, runtimeIdentity, existingVersion, pythonSkills, options))
		) {
			reportProgress(options, "✓ ready");
			return python;
		}

		const uv = await ensureUv(options);
		const hadVenv = existsSync(venv);
		reportProgress(options, "› setting up python kernel (one-time, ~30s)…");
		if (hadVenv) {
			reportProgress(options, "rebuilding kernel venv");
			await rm(venv, { recursive: true, force: true });
		}

		await bootstrapVenv(uv, venv, pythonSkills, options);
	} catch (error) {
		throw formatBootstrapFailure(error);
	} finally {
		await releaseLock().catch(() => undefined);
	}

	reportProgress(options, "✓ ready");
	return python;
}

export function ensureKernelPython(options: EnsureKernelPythonOptions = {}): Promise<string> {
	const pythonSkills = normalizePythonSkills(options.pythonSkills);
	const key = ensureKernelPythonKey(pythonSkills);
	if (inFlightEnsureKernelPython?.key === key) return inFlightEnsureKernelPython.promise;

	const promise = ensureKernelPythonUncached(options, pythonSkills).finally(() => {
		if (inFlightEnsureKernelPython?.promise === promise) inFlightEnsureKernelPython = null;
	});
	inFlightEnsureKernelPython = { key, promise };
	return promise;
}
