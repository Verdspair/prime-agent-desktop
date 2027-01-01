import { accessSync, constants, existsSync, statSync } from "node:fs";
import { basename, dirname, isAbsolute, join, posix, resolve, win32 } from "node:path";
import { isBunBinary } from "../config.js";
import { getNativeInstallation } from "../utils/native-installation.js";

export interface CliSubprocessLaunchSpec {
	command: string;
	args: string[];
}

export function createUpdatedCliSubprocessLaunchSpec(args: readonly string[]): CliSubprocessLaunchSpec {
	const native = isBunBinary ? getNativeInstallation() : undefined;
	return native ? { command: native.launcher, args: [...args] } : createCliSubprocessLaunchSpec(args);
}

export function createCliSubprocessEnv(
	source: NodeJS.ProcessEnv = process.env,
	entrypoint = process.argv[1],
	execArgs: readonly string[] = process.execArgv,
): NodeJS.ProcessEnv {
	const environment = { ...source };
	if (environment.TSX_TSCONFIG_PATH !== undefined || !entrypoint || !execArgs.some((arg) => arg.includes("tsx"))) {
		return environment;
	}
	let directory = dirname(resolve(entrypoint));
	while (true) {
		const tsconfigPath = join(directory, "tsconfig.json");
		if (existsSync(tsconfigPath) && existsSync(join(directory, "node_modules", "tsx", "package.json"))) {
			environment.TSX_TSCONFIG_PATH = tsconfigPath;
			return environment;
		}
		const parent = dirname(directory);
		if (parent === directory) {
			return environment;
		}
		directory = parent;
	}
}

function quoteCommandArgument(value: string): string {
	return /^[A-Za-z0-9_./:@%+=,-]+$/.test(value) ? value : `'${value.replaceAll("'", `'"'"'`)}'`;
}

export function formatCurrentCliCommand(args: readonly string[], environment: NodeJS.ProcessEnv = process.env): string {
	const launcherPath = environment.PRIME_AGENT_LAUNCHER_PATH;
	if (launcherPath) {
		return [launcherPath, ...args].map(quoteCommandArgument).join(" ");
	}
	const launch = createCliSubprocessLaunchSpec(args, undefined, undefined, undefined, { env: environment });
	return [launch.command, ...launch.args].map(quoteCommandArgument).join(" ");
}

const HOMEBREW_CELLAR_BIN_PATTERN = /^(.+)[/\\]Cellar[/\\]([^/\\]+)[/\\][^/\\]+[/\\]bin[/\\]([^/\\]+)$/;
const NATIVE_RELEASE_BIN_PATTERN = /^(.+)[/\\]releases[/\\][^/\\]+[/\\]([^/\\]+)$/;
const STANDARD_POSIX_BIN_DIRS = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] as const;
const DIRECT_WINDOWS_EXECUTABLE_EXTS = new Set([".exe", ".com"]);

export interface ResolveSubprocessExecutableOptions {
	env?: NodeJS.ProcessEnv;
	platform?: NodeJS.Platform;
	exists?: (path: string) => boolean;
	isBun?: boolean;
}

function isRunnableFile(filePath: string): boolean {
	try {
		if (!statSync(filePath).isFile()) {
			return false;
		}
		if (process.platform !== "win32") {
			accessSync(filePath, constants.X_OK);
		}
		return true;
	} catch {
		return false;
	}
}

function splitWindowsPath(raw: string): string[] {
	const entries: string[] = [];
	let current = "";
	let inQuotes = false;
	for (const ch of raw) {
		if (ch === '"') {
			inQuotes = !inQuotes;
			continue;
		}
		if (ch === ";" && !inQuotes) {
			entries.push(current);
			current = "";
			continue;
		}
		current += ch;
	}
	entries.push(current);
	return entries;
}

function readWindowsEnvValues(env: NodeJS.ProcessEnv, lowerName: string): string[] {
	const values: string[] = [];
	for (const [key, value] of Object.entries(env)) {
		if (key.toLowerCase() === lowerName && value) {
			values.push(value);
		}
	}
	// Later keys win when objects like `{ ...process.env, ...launchEnv }` contain both `Path` and `PATH`.
	values.reverse();
	return values;
}

function readPathDirectories(env: NodeJS.ProcessEnv, platform: NodeJS.Platform): string[] {
	if (platform !== "win32") {
		const raw = env.PATH ?? "";
		return raw ? raw.split(":") : [];
	}
	const entries: string[] = [];
	for (const raw of readWindowsEnvValues(env, "path")) {
		entries.push(...splitWindowsPath(raw));
	}
	return entries;
}

function isAbsolutePathDir(dir: string, platform: NodeJS.Platform): boolean {
	if (platform === "win32") {
		return /^[A-Za-z]:[/\\]/.test(dir) || (dir.length > 2 && dir.startsWith("\\\\"));
	}
	return posix.isAbsolute(dir);
}

function getCandidateBinNames(binName: string, env: NodeJS.ProcessEnv, platform: NodeJS.Platform): string[] {
	if (platform !== "win32" || DIRECT_WINDOWS_EXECUTABLE_EXTS.has(win32.extname(binName).toLowerCase())) {
		return [binName];
	}
	const rawPathext = readWindowsEnvValues(env, "pathext")[0];
	const exts: string[] = [];
	if (rawPathext) {
		for (const rawExt of rawPathext.split(";")) {
			const ext = rawExt.trim().toLowerCase();
			if (DIRECT_WINDOWS_EXECUTABLE_EXTS.has(ext) && !exts.includes(ext)) {
				exts.push(ext);
			}
		}
	}
	if (!exts.includes(".exe")) {
		exts.unshift(".exe");
	}
	return [...exts.map((ext) => `${binName}${ext}`), binName];
}

/**
 * Resolve a live runtime executable for spawning child processes.
 *
 * Node.js sets `process.execPath` to the startup realpath (for example
 * `/opt/homebrew/Cellar/node/26.13.0_2/bin/node`). When a package manager or
 * version manager upgrades Node while a long-lived daemon supervisor is still
 * running, that versioned Cellar path disappears and every subsequent worker
 * spawn fails with `ENOENT`. Fall back to the stable package-manager prefix,
 * `PATH`, or standard system bin dirs only when `executable` no longer exists.
 */
export function resolveSubprocessExecutable(
	executable: string = process.execPath,
	options: ResolveSubprocessExecutableOptions = {},
): string {
	const exists = options.exists ?? isRunnableFile;
	if (!executable || exists(executable)) {
		return executable;
	}

	const isBun = options.isBun ?? isBunBinary;
	if (isBun) {
		const nativeLauncher = getNativeInstallation(executable)?.launcher;
		if (nativeLauncher && exists(nativeLauncher)) {
			return nativeLauncher;
		}
	}

	const platform = options.platform ?? process.platform;
	const pathOps = platform === "win32" ? win32 : posix;
	const env = options.env ?? process.env;
	const candidates: string[] = [];

	if (isBun) {
		const nativeReleaseMatch = NATIVE_RELEASE_BIN_PATTERN.exec(executable);
		if (nativeReleaseMatch) {
			const [, root, releaseBinName] = nativeReleaseMatch;
			if (root && releaseBinName) {
				candidates.push(pathOps.join(root, "bin", releaseBinName));
			}
		}
	}

	const cellarMatch = HOMEBREW_CELLAR_BIN_PATTERN.exec(executable);
	if (cellarMatch) {
		const [, prefix, formula, binName] = cellarMatch;
		if (prefix && formula && binName) {
			candidates.push(pathOps.join(prefix, "opt", formula, "bin", binName));
			candidates.push(pathOps.join(prefix, "bin", binName));
		}
	}

	const binName = pathOps.basename(executable) || basename(executable);
	if (binName) {
		const candidateBinNames = getCandidateBinNames(binName, env, platform);
		for (const entry of readPathDirectories(env, platform)) {
			const dir = entry.trim();
			if (!dir || !isAbsolutePathDir(dir, platform)) continue;
			for (const candidateName of candidateBinNames) {
				candidates.push(pathOps.join(dir, candidateName));
			}
		}
		if (platform !== "win32") {
			for (const dir of STANDARD_POSIX_BIN_DIRS) {
				candidates.push(posix.join(dir, binName));
			}
		}
	}

	const dedupKey = (candidate: string): string =>
		platform === "win32" ? win32.normalize(candidate).toLowerCase() : posix.normalize(candidate);
	const seen = new Set<string>([dedupKey(executable)]);
	for (const candidate of candidates) {
		const key = dedupKey(candidate);
		if (seen.has(key)) continue;
		seen.add(key);
		if (exists(candidate)) {
			return candidate;
		}
	}
	return executable;
}

export function createCliSubprocessLaunchSpec(
	args: readonly string[],
	executable = process.execPath,
	execArgs: readonly string[] = process.execArgv,
	entrypoint = process.argv[1],
	options?: ResolveSubprocessExecutableOptions,
): CliSubprocessLaunchSpec {
	const command = resolveSubprocessExecutable(executable, options);
	if (isBunBinary) {
		return { command, args: [...args] };
	}
	if (!entrypoint) {
		throw new Error("Cannot determine current CLI entrypoint for subprocess launch");
	}
	const resolvedEntrypoint = isAbsolute(entrypoint) ? entrypoint : resolve(entrypoint);
	return { command, args: [...execArgs, resolvedEntrypoint, ...args] };
}
