import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { getAgentDir, getSessionsDir } from "../src/config.js";
import {
	applyVitestPathIsolation,
	captureEnv,
	isDefaultUserAgentPath,
	reassertVitestPathIsolation,
	VITEST_AGENT_DIR_ENV,
	VITEST_ISOLATED_AGENT_DIR_MARKER,
	VITEST_LEGACY_SESSION_DIR_ENV,
	VITEST_SESSION_DIR_ENV,
} from "./vitest-global-setup.js";

describe("vitest path isolation", () => {
	it("isolates the live Vitest environment away from real ~/.prime/agent and ambient worker vars", () => {
		expect(isDefaultUserAgentPath(getAgentDir())).toBe(false);
		expect(isDefaultUserAgentPath(getSessionsDir())).toBe(false);
		expect(process.env[VITEST_ISOLATED_AGENT_DIR_MARKER]).toBeTruthy();
		expect(process.env.RLM_DEPTH).toBeUndefined();
		expect(process.env.PRIME_AGENT_INTERNAL_DAEMON_WORKER).toBeUndefined();
	});

	it("classifies unset, default, nested, tilde, symlinked, sibling, dotdot-prefixed, and Windows paths", () => {
		const fakeRoot = realpathSync(mkdtempSync(join(tmpdir(), "pa-vitest-iso-home-")));
		try {
			const fakeHome = join(fakeRoot, "home");
			const realAgent = join(fakeHome, ".prime", "agent");
			mkdirSync(realAgent, { recursive: true });
			const symlinkAgent = join(fakeRoot, "agent-link");
			symlinkSync(realAgent, symlinkAgent);
			const symlinkHome = join(fakeRoot, "home-link");
			symlinkSync(fakeHome, symlinkHome);

			expect(isDefaultUserAgentPath(undefined, { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath("   ", { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath("~/.prime/agent", { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath("~/.prime/agent/", { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath("~/.prime/agent/sessions", { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath("~/.prime/agent/sessions/..", { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath(join(realAgent, "..dotdot-child"), { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath(realAgent, { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath(join(realAgent, "sessions", "nested"), { home: fakeHome })).toBe(true);
			expect(isDefaultUserAgentPath(symlinkAgent, { home: fakeHome })).toBe(true);
			expect(
				isDefaultUserAgentPath(join(symlinkHome, ".prime", "agent", "not-created-yet"), { home: fakeHome }),
			).toBe(true);
			expect(isDefaultUserAgentPath("~", { home: fakeHome })).toBe(false);
			expect(isDefaultUserAgentPath("~/.prime", { home: fakeHome })).toBe(false);
			expect(isDefaultUserAgentPath("~/.prime/agent-test", { home: fakeHome })).toBe(false);
			expect(isDefaultUserAgentPath(join(fakeHome, ".prime", "agent-test"), { home: fakeHome })).toBe(false);
			expect(isDefaultUserAgentPath(join(fakeRoot, "custom-agent"), { home: fakeHome })).toBe(false);

			// Synthetic Windows path classification (case-insensitive, backslash tilde, cross-drive, dotdot-prefixed child).
			const winOpts = { home: "C:\\Users\\Alice", platform: "win32" as const };
			expect(isDefaultUserAgentPath("~\\.prime\\agent", winOpts)).toBe(true);
			expect(isDefaultUserAgentPath("~/.prime/agent/sessions", winOpts)).toBe(true);
			expect(isDefaultUserAgentPath("c:\\users\\alice\\.prime\\agent\\sessions", winOpts)).toBe(true);
			expect(isDefaultUserAgentPath("C:\\Users\\Alice\\.prime\\agent\\..dotdot-child", winOpts)).toBe(true);
			expect(isDefaultUserAgentPath("C:\\Users\\Alice\\.prime", winOpts)).toBe(false);
			expect(isDefaultUserAgentPath("C:\\Users\\Alice\\.prime\\agent-custom", winOpts)).toBe(false);
			expect(isDefaultUserAgentPath("D:\\Users\\Alice\\.prime\\agent", winOpts)).toBe(false);
		} finally {
			rmSync(fakeRoot, { recursive: true, force: true });
		}
	});

	it("creates and cleans up a temp agent dir when unset or pointing at real ~/.prime/agent", () => {
		const fakeRoot = realpathSync(mkdtempSync(join(tmpdir(), "pa-vitest-iso-run-")));
		try {
			const fakeHome = join(fakeRoot, "home");
			mkdirSync(fakeHome, { recursive: true });
			const env: NodeJS.ProcessEnv = {
				[VITEST_AGENT_DIR_ENV]: join(fakeHome, ".prime", "agent"),
				[VITEST_SESSION_DIR_ENV]: join(fakeHome, ".prime", "agent", "sessions"),
				[VITEST_LEGACY_SESSION_DIR_ENV]: "~/.prime/agent/sessions",
				RLM_DEPTH: "1",
				RLM_GLOBAL_HARNESS_STATE_DIR: join(fakeHome, ".prime", "agent", "harness"),
				PRIME_AGENT_INTERNAL_DAEMON_WORKER: "1",
				PRIME_AGENT_INTERNAL_FUTURE_HANDOFF: "secret",
			};

			const handle = applyVitestPathIsolation(env, { home: fakeHome, tempBase: fakeRoot });
			expect(handle.runRoot).toBeTruthy();
			expect(existsSync(handle.isolatedAgentDir)).toBe(true);
			expect(env[VITEST_AGENT_DIR_ENV]).toBe(handle.isolatedAgentDir);
			expect(env[VITEST_ISOLATED_AGENT_DIR_MARKER]).toBe(handle.isolatedAgentDir);
			expect(env[VITEST_SESSION_DIR_ENV]).toBeUndefined();
			expect(env[VITEST_LEGACY_SESSION_DIR_ENV]).toBeUndefined();
			expect(env.RLM_DEPTH).toBeUndefined();
			expect(env.RLM_GLOBAL_HARNESS_STATE_DIR).toBeUndefined();
			expect(env.PRIME_AGENT_INTERNAL_DAEMON_WORKER).toBeUndefined();
			expect(env.PRIME_AGENT_INTERNAL_FUTURE_HANDOFF).toBeUndefined();

			handle.cleanup();
			expect(existsSync(handle.runRoot!)).toBe(false);
			expect(env[VITEST_AGENT_DIR_ENV]).toBe(join(fakeHome, ".prime", "agent"));
			expect(env[VITEST_SESSION_DIR_ENV]).toBe(join(fakeHome, ".prime", "agent", "sessions"));
			expect(env[VITEST_LEGACY_SESSION_DIR_ENV]).toBe("~/.prime/agent/sessions");
			expect(env[VITEST_ISOLATED_AGENT_DIR_MARKER]).toBeUndefined();
			expect(env.RLM_DEPTH).toBe("1");
			expect(env.RLM_GLOBAL_HARNESS_STATE_DIR).toBe(join(fakeHome, ".prime", "agent", "harness"));
			expect(env.PRIME_AGENT_INTERNAL_DAEMON_WORKER).toBe("1");
			expect(env.PRIME_AGENT_INTERNAL_FUTURE_HANDOFF).toBe("secret");
		} finally {
			rmSync(fakeRoot, { recursive: true, force: true });
		}
	});

	it("preserves explicit custom/temp agent and session paths while stripping default session overrides", () => {
		const fakeRoot = realpathSync(mkdtempSync(join(tmpdir(), "pa-vitest-iso-custom-")));
		try {
			const fakeHome = join(fakeRoot, "home");
			const customAgent = join(fakeRoot, "custom-agent-dir-for-test");
			const customSessions = join(fakeRoot, "custom-sessions-dir-for-test");
			const env: NodeJS.ProcessEnv = {
				[VITEST_AGENT_DIR_ENV]: ` ${customAgent} `,
				[VITEST_SESSION_DIR_ENV]: customSessions,
				[VITEST_LEGACY_SESSION_DIR_ENV]: join(fakeHome, ".prime", "agent", "sessions"),
			};

			const handle = applyVitestPathIsolation(env, { home: fakeHome });
			expect(handle.runRoot).toBeUndefined();
			expect(handle.isolatedAgentDir).toBe(customAgent);
			expect(env[VITEST_AGENT_DIR_ENV]).toBe(customAgent);
			expect(env[VITEST_SESSION_DIR_ENV]).toBe(customSessions);
			expect(env[VITEST_LEGACY_SESSION_DIR_ENV]).toBeUndefined();

			handle.cleanup();
			expect(env[VITEST_AGENT_DIR_ENV]).toBe(` ${customAgent} `);
			expect(env[VITEST_SESSION_DIR_ENV]).toBe(customSessions);
			expect(env[VITEST_LEGACY_SESSION_DIR_ENV]).toBe(join(fakeHome, ".prime", "agent", "sessions"));
		} finally {
			rmSync(fakeRoot, { recursive: true, force: true });
		}
	});

	it("reasserts isolated agent dir across deleted/leaked paths and strips leaked session and runtime vars", () => {
		const fakeRoot = realpathSync(mkdtempSync(join(tmpdir(), "pa-vitest-reassert-")));
		try {
			const fakeHome = join(fakeRoot, "home");
			const isolatedAgent = join(fakeRoot, "isolated-agent");
			const env: NodeJS.ProcessEnv = {
				[VITEST_ISOLATED_AGENT_DIR_MARKER]: isolatedAgent,
				[VITEST_AGENT_DIR_ENV]: join(fakeRoot, "stale-previous-test-agent"),
				[VITEST_SESSION_DIR_ENV]: join(fakeHome, ".prime", "agent", "sessions"),
				[VITEST_LEGACY_SESSION_DIR_ENV]: "~/.prime/agent/sessions",
				RLM_DEPTH: "2",
				PRIME_AGENT_INTERNAL_DAEMON_WORKER: "1",
				PRIME_AGENT_INTERNAL_DAEMON_SUPERVISOR_REGISTRY_DIR: join(fakeRoot, "reg"),
			};

			reassertVitestPathIsolation(env, { home: fakeHome });
			expect(env[VITEST_AGENT_DIR_ENV]).toBe(isolatedAgent);
			expect(env[VITEST_SESSION_DIR_ENV]).toBeUndefined();
			expect(env[VITEST_LEGACY_SESSION_DIR_ENV]).toBeUndefined();
			expect(env.RLM_DEPTH).toBeUndefined();
			expect(env.PRIME_AGENT_INTERNAL_DAEMON_WORKER).toBeUndefined();
			expect(env.PRIME_AGENT_INTERNAL_DAEMON_SUPERVISOR_REGISTRY_DIR).toBeUndefined();
		} finally {
			rmSync(fakeRoot, { recursive: true, force: true });
		}
	});

	it("captureEnv clears requested keys and restores both cleared and preserved keys", () => {
		const env: NodeJS.ProcessEnv = {
			CLEAR_ME: "before",
			KEEP_ME: "initial",
		};
		const restore = captureEnv(["CLEAR_ME", "WAS_UNSET"], ["KEEP_ME"], env);
		expect(env.CLEAR_ME).toBeUndefined();
		expect(env.WAS_UNSET).toBeUndefined();
		expect(env.KEEP_ME).toBe("initial");

		env.KEEP_ME = "mutated";
		env.WAS_UNSET = "added";
		restore();
		expect(env.CLEAR_ME).toBe("before");
		expect(env.KEEP_ME).toBe("initial");
		expect("WAS_UNSET" in env).toBe(false);
	});
});
