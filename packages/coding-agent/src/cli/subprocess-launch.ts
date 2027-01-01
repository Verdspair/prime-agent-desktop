import { existsSync } from "node:fs";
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
	const launch = createCliSubprocessLaunchSpec(args);
	return [launch.command, ...launch.args].map(quoteCommandArgument).join(" ");
}

const HOMEBREW_CELLAR_BIN_PATTERN = /^(.+)[/\\]Cellar[/\\]([^/\\]+)[/\\][^/\\]+[/\\]bin[/\\]([^/\\]+)$/;
const STANDARD_POSIX_BIN_DIRS = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] as const;

export interface ResolveSubprocessExecutableOptions {
	env?: NodeJS.ProcessEnv;
	platform?: NodeJS.Platform;
	exists?: (path: string) => boolean;
	isBun?: boolean;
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
	const exists = options.exists ?? existsSync;
	if (!executable || exists(executable)) {
		return executable;
	}

	const isBun = options.isBun ?? isBunBinary;
	if (isBun) {
		const nativeLauncher = getNativeInstallation()?.launcher;
		if (nativeLauncher && exists(nativeLauncher)) {
			return nativeLauncher;
		}
	}

	const platform = options.platform ?? process.platform;
	const pathOps = platform === "win32" ? win32 : posix;
	const env = options.env ?? process.env;
	const candidates: string[] = [];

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
		const rawPath = platform === "win32" ? (env.Path ?? env.PATH ?? "") : (env.PATH ?? "");
		const delimiter = platform === "win32" ? ";" : ":";
		for (const entry of rawPath.split(delimiter)) {
			const dir = entry.trim();
			if (!dir) continue;
			candidates.push(pathOps.join(dir, binName));
		}
		if (platform !== "win32") {
			for (const dir of STANDARD_POSIX_BIN_DIRS) {
				candidates.push(posix.join(dir, binName));
			}
		}
	}

	const seen = new Set<string>([executable]);
	for (const candidate of candidates) {
		if (seen.has(candidate)) continue;
		seen.add(candidate);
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
): CliSubprocessLaunchSpec {
	const command = resolveSubprocessExecutable(executable);
	if (isBunBinary) {
		return { command, args: [...args] };
	}
	if (!entrypoint) {
		throw new Error("Cannot determine current CLI entrypoint for subprocess launch");
	}
	const resolvedEntrypoint = isAbsolute(entrypoint) ? entrypoint : resolve(entrypoint);
	return { command, args: [...execArgs, resolvedEntrypoint, ...args] };
}
