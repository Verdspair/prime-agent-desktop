import { mkdirSync, mkdtempSync, realpathSync, rmSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, posix, win32 } from "node:path";

export const VITEST_AGENT_DIR_ENV = "PRIME_AGENT_CODING_AGENT_DIR";
export const VITEST_SESSION_DIR_ENV = "PRIME_AGENT_SESSION_DIR";
export const VITEST_LEGACY_SESSION_DIR_ENV = "PRIME_AGENT_CODING_AGENT_SESSION_DIR";
export const VITEST_SESSION_DIR_ENV_VARS = [VITEST_SESSION_DIR_ENV, VITEST_LEGACY_SESSION_DIR_ENV] as const;
export const VITEST_ISOLATED_AGENT_DIR_MARKER = "__PRIME_AGENT_VITEST_ISOLATED_AGENT_DIR";

/**
 * Ambient runtime variables injected by an enclosing Prime Agent worker/subagent
 * session. Stripping these (along with any `PRIME_AGENT_INTERNAL_*` handoff vars)
 * keeps Vitest runs deterministic (for example `RLM_DEPTH` stays 0) and prevents
 * tests from writing into a live parent worker's journals or harness state under
 * `~/.prime/agent`.
 */
export const VITEST_AMBIENT_RLM_ENV_VARS = [
	"RLM_DEPTH",
	"RLM_MAX_DEPTH",
	"RLM_SESSION_DIR",
	"RLM_HARNESS_STATE_DIR",
	"RLM_GLOBAL_HARNESS_STATE_DIR",
	"RLM_LEDGER_DIR",
] as const;

const INTERNAL_DAEMON_ENV_PREFIX = "PRIME_AGENT_INTERNAL_";

export interface PathIsolationOptions {
	home?: string;
	platform?: NodeJS.Platform;
}

/**
 * Snapshots the specified env vars and returns a restore callback.
 * Keys in `clearKeys` are deleted immediately; keys in `preserveKeys` are only saved for restore.
 */
export function captureEnv(
	clearKeys: readonly string[],
	preserveKeys: readonly string[] = [],
	env: NodeJS.ProcessEnv = process.env,
): () => void {
	const saved = new Map<string, string | undefined>();
	for (const key of [...clearKeys, ...preserveKeys]) {
		if (!saved.has(key)) {
			saved.set(key, env[key]);
		}
	}
	for (const key of clearKeys) {
		delete env[key];
	}
	return () => {
		for (const [key, value] of saved) {
			if (value === undefined) delete env[key];
			else env[key] = value;
		}
	};
}

function collectAmbientRuntimeEnvKeys(env: NodeJS.ProcessEnv): string[] {
	const keys: string[] = [...VITEST_AMBIENT_RLM_ENV_VARS];
	for (const key of Object.keys(env)) {
		if (key.startsWith(INTERNAL_DAEMON_ENV_PREFIX)) {
			keys.push(key);
		}
	}
	return keys;
}

function pathForPlatform(platform: NodeJS.Platform) {
	return platform === "win32" ? win32 : posix;
}

function expandTilde(input: string, home: string, platform: NodeJS.Platform): string {
	if (input === "~") return home;
	if (input.startsWith("~/") || (platform === "win32" && input.startsWith("~\\"))) {
		return pathForPlatform(platform).join(home, input.slice(2));
	}
	return input;
}

function canonicalizePath(
	targetPath: string,
	home: string,
	platform: NodeJS.Platform,
	resolveSymlinks: boolean,
): string {
	const pathImpl = pathForPlatform(platform);
	const resolved = pathImpl.resolve(expandTilde(targetPath, home, platform));
	if (!resolveSymlinks) {
		return resolved;
	}
	try {
		return realpathSync(resolved);
	} catch {
		const missingParts: string[] = [];
		let cursor = resolved;
		while (true) {
			const parent = pathImpl.dirname(cursor);
			if (parent === cursor) return resolved;
			missingParts.unshift(pathImpl.basename(cursor));
			cursor = parent;
			try {
				return pathImpl.join(realpathSync(cursor), ...missingParts);
			} catch {
				// Walk up to the nearest existing ancestor so symlinked prefixes normalize identically.
			}
		}
	}
}

function isWithinOrEqual(candidate: string, root: string, platform: NodeJS.Platform): boolean {
	const pathImpl = pathForPlatform(platform);
	const normCandidate = platform === "win32" ? candidate.toLowerCase() : candidate;
	const normRoot = platform === "win32" ? root.toLowerCase() : root;
	const rel = pathImpl.relative(normRoot, normCandidate);
	return rel === "" || (rel !== ".." && !rel.startsWith(`..${pathImpl.sep}`) && !pathImpl.isAbsolute(rel));
}

/**
 * Returns true when an env var value is empty/unset or points at (or inside) the
 * real user `~/.prime/agent` directory rather than a custom/temp test path.
 */
export function isDefaultUserAgentPath(envValue: string | undefined, options: PathIsolationOptions = {}): boolean {
	if (!envValue || !envValue.trim()) return true;
	const home = options.home ?? homedir();
	const platform = options.platform ?? process.platform;
	const resolveSymlinks = options.platform === undefined;
	const pathImpl = pathForPlatform(platform);
	const realDefaultAgentDir = canonicalizePath(
		pathImpl.join(home, ".prime", "agent"),
		home,
		platform,
		resolveSymlinks,
	);
	const candidate = canonicalizePath(envValue.trim(), home, platform, resolveSymlinks);
	return isWithinOrEqual(candidate, realDefaultAgentDir, platform);
}

function stripDefaultSessionDirEnvVars(env: NodeJS.ProcessEnv, options: PathIsolationOptions = {}): void {
	for (const sessionVar of VITEST_SESSION_DIR_ENV_VARS) {
		const raw = env[sessionVar];
		if (raw !== undefined && isDefaultUserAgentPath(raw, options)) {
			delete env[sessionVar];
		}
	}
}

export interface VitestIsolationHandle {
	runRoot?: string;
	isolatedAgentDir: string;
	cleanup: () => void;
}

/**
 * Ensures Vitest runs never write into the real `~/.prime/agent` or
 * `~/.prime/agent/sessions` directory unless the caller already pointed the
 * env vars at an isolated temp/custom path.
 *
 * Note: `PRIME_AGENT_SESSION_DIR` overrides `getSessionsDir(explicitAgentDir)`
 * even when an explicit `agentDir` is passed, so we leave it unset (and strip
 * it if it pointed at real `~/.prime/agent/...`) rather than forcing it globally.
 * With `PRIME_AGENT_CODING_AGENT_DIR` set to `<runRoot>/agent`, default
 * `getSessionsDir()` resolves cleanly to `<runRoot>/agent/sessions` while tests
 * passing an explicit `agentDir` still get `<agentDir>/sessions`.
 */
export function applyVitestPathIsolation(
	env: NodeJS.ProcessEnv = process.env,
	options: PathIsolationOptions & { tempBase?: string } = {},
): VitestIsolationHandle {
	const restoreEnv = captureEnv(
		collectAmbientRuntimeEnvKeys(env),
		[VITEST_AGENT_DIR_ENV, ...VITEST_SESSION_DIR_ENV_VARS, VITEST_ISOLATED_AGENT_DIR_MARKER],
		env,
	);

	let runRoot: string | undefined;
	let isolatedAgentDir: string;

	if (isDefaultUserAgentPath(env[VITEST_AGENT_DIR_ENV], options)) {
		runRoot = realpathSync(mkdtempSync(join(options.tempBase ?? tmpdir(), "prime-agent-vitest-")));
		isolatedAgentDir = join(runRoot, "agent");
		mkdirSync(isolatedAgentDir, { recursive: true });
	} else {
		isolatedAgentDir = env[VITEST_AGENT_DIR_ENV]!.trim();
	}

	env[VITEST_AGENT_DIR_ENV] = isolatedAgentDir;
	env[VITEST_ISOLATED_AGENT_DIR_MARKER] = isolatedAgentDir;
	stripDefaultSessionDirEnvVars(env, options);

	return {
		runRoot,
		isolatedAgentDir,
		cleanup: () => {
			restoreEnv();
			if (runRoot) {
				rmSync(runRoot, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
			}
		},
	};
}

/**
 * Re-asserts per-run isolation before each test file in a reused worker process
 * in case an earlier test file cleared or leaked `PRIME_AGENT_CODING_AGENT_DIR`,
 * default session path overrides, or ambient runtime env vars.
 */
export function reassertVitestPathIsolation(
	env: NodeJS.ProcessEnv = process.env,
	options: PathIsolationOptions = {},
): void {
	const isolatedAgentDir = env[VITEST_ISOLATED_AGENT_DIR_MARKER];
	if (!isolatedAgentDir) return;
	env[VITEST_AGENT_DIR_ENV] = isolatedAgentDir;
	stripDefaultSessionDirEnvVars(env, options);
	for (const runtimeVar of collectAmbientRuntimeEnvKeys(env)) {
		delete env[runtimeVar];
	}
}

export default function setup(): () => void {
	const handle = applyVitestPathIsolation(process.env);
	return () => {
		handle.cleanup();
	};
}
