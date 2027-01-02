import {
	existsSync,
	lstatSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	readlinkSync,
	realpathSync,
	rmSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { registerOAuthProvider, unregisterOAuthProvider } from "@earendil-works/pi-ai/oauth";
import lockfile from "proper-lockfile";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { CONFIG_DIR_NAME } from "../src/config.js";
import { AuthStorage, type AuthStorageBackend, FileAuthStorageBackend } from "../src/core/auth-storage.js";
import {
	FileSettingsStorage,
	SettingsManager,
	type SettingsScope,
	type SettingsStorage,
} from "../src/core/settings-manager.js";

function createDeferred<T = void>() {
	let resolve!: (value: T | PromiseLike<T>) => void;
	let reject!: (reason?: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

describe("AuthStorage & SettingsManager reliability", () => {
	let tempRoot: string;
	const registeredProviders: string[] = [];

	beforeEach(() => {
		tempRoot = mkdtempSync(join(tmpdir(), "pa-b2i-reliability-"));
	});

	afterEach(() => {
		for (const providerId of registeredProviders.splice(0)) {
			unregisterOAuthProvider(providerId);
		}
		if (tempRoot && existsSync(tempRoot)) {
			rmSync(tempRoot, { recursive: true, force: true });
		}
	});

	describe("Finding #1: FileAuthStorageBackend canonical symlink locking", () => {
		test("sync withLock and async withLockAsync lock the same canonical target path for symlinked auth.json", async () => {
			const dotfilesDir = join(tempRoot, "dotfiles");
			const agentDir = join(tempRoot, "agent");
			mkdirSync(dotfilesDir, { recursive: true });
			mkdirSync(agentDir, { recursive: true });

			const realAuthPath = join(dotfilesDir, "auth.json");
			const symlinkAuthPath = join(agentDir, "auth.json");
			writeFileSync(realAuthPath, "{}", "utf-8");
			symlinkSync(realAuthPath, symlinkAuthPath);
			const canonicalTarget = realpathSync(realAuthPath);

			const symlinkBackend = new FileAuthStorageBackend(symlinkAuthPath);

			// Sync lock must acquire on the canonical target, not the symlink path.
			symlinkBackend.withLock((current) => {
				expect(current).toBe("{}");
				expect(lockfile.checkSync(canonicalTarget, { realpath: false })).toBe(true);
				expect(lockfile.checkSync(symlinkAuthPath, { realpath: false })).toBe(false);
				return { result: undefined };
			});
			expect(lockfile.checkSync(canonicalTarget, { realpath: false })).toBe(false);

			// Async lock must acquire on the exact same canonical target path.
			const enteredAsync = createDeferred<void>();
			const releaseAsync = createDeferred<void>();
			const asyncOp = symlinkBackend.withLockAsync(async () => {
				enteredAsync.resolve();
				expect(lockfile.checkSync(canonicalTarget, { realpath: false })).toBe(true);
				expect(lockfile.checkSync(symlinkAuthPath, { realpath: false })).toBe(false);
				await releaseAsync.promise;
				return { result: "ok", next: JSON.stringify({ asyncKey: { type: "api_key", key: "v1" } }) };
			});

			await enteredAsync.promise;
			// A direct real-path lock attempt must see ELOCKED while symlink-path async lock is held.
			expect(() => lockfile.lockSync(canonicalTarget, { realpath: false })).toThrow(/already being held|ELOCKED/i);

			releaseAsync.resolve();
			expect(await asyncOp).toBe("ok");
			expect(lstatSync(symlinkAuthPath).isSymbolicLink()).toBe(true);
			expect(readlinkSync(symlinkAuthPath)).toBe(realAuthPath);
			expect(JSON.parse(readFileSync(realAuthPath, "utf-8"))).toEqual({
				asyncKey: { type: "api_key", key: "v1" },
			});
		});

		test("dangling symlink auth.json creates target file through symlink without replacing the link", () => {
			const agentDir = join(tempRoot, "agent");
			mkdirSync(agentDir, { recursive: true });
			const missingTarget = join(tempRoot, "dotfiles", "nested", "auth.json");
			const symlinkAuthPath = join(agentDir, "auth.json");
			symlinkSync(missingTarget, symlinkAuthPath);

			const auth = AuthStorage.create(symlinkAuthPath);
			auth.set("openai", { type: "api_key", key: "sk-dangling" });

			expect(auth.drainErrors()).toEqual([]);
			expect(lstatSync(symlinkAuthPath).isSymbolicLink()).toBe(true);
			expect(readlinkSync(symlinkAuthPath)).toBe(missingTarget);
			expect(existsSync(missingTarget)).toBe(true);
			expect(JSON.parse(readFileSync(missingTarget, "utf-8"))).toEqual({
				openai: { type: "api_key", key: "sk-dangling" },
			});
		});
	});

	describe("Finding #2: OAuth refresh lock decoupling and transient error recovery", () => {
		test("concurrent credential writes succeed immediately while OAuth network refresh is in flight on symlinked auth.json", async () => {
			const dotfilesDir = join(tempRoot, "dotfiles");
			const agentDir = join(tempRoot, "agent");
			mkdirSync(dotfilesDir, { recursive: true });
			mkdirSync(agentDir, { recursive: true });

			const realAuthPath = join(dotfilesDir, "auth.json");
			const symlinkAuthPath = join(agentDir, "auth.json");
			const providerId = `test-oauth-decoupled-${Date.now()}`;
			registeredProviders.push(providerId);

			const refreshStarted = createDeferred<void>();
			const allowRefreshFinish = createDeferred<void>();
			let refreshCalls = 0;

			registerOAuthProvider({
				id: providerId,
				name: "Decoupled Test OAuth",
				async login() {
					throw new Error("unused");
				},
				async refreshToken(credentials) {
					refreshCalls += 1;
					refreshStarted.resolve();
					await allowRefreshFinish.promise;
					return {
						...credentials,
						access: "fresh-access-token",
						refresh: "rotated-refresh-token",
						expires: Date.now() + 600_000,
					};
				},
				getApiKey(credentials) {
					return `Bearer ${credentials.access}`;
				},
			});

			writeFileSync(
				realAuthPath,
				JSON.stringify({
					[providerId]: {
						type: "oauth",
						access: "expired-access",
						refresh: "initial-refresh",
						expires: Date.now() - 10_000,
					},
					staleProvider: {
						type: "api_key",
						key: "to-be-removed",
					},
				}),
				"utf-8",
			);
			symlinkSync(realAuthPath, symlinkAuthPath);
			const canonicalTarget = realpathSync(realAuthPath);

			const daemonAuth = AuthStorage.create(symlinkAuthPath);
			const refreshPromise1 = daemonAuth.getApiKey(providerId);
			const refreshPromise2 = daemonAuth.getApiKey(providerId);

			await refreshStarted.promise;

			// auth.json.lock must be free during the network OAuth refresh.
			expect(lockfile.checkSync(canonicalTarget, { realpath: false })).toBe(false);

			// Another instance (simulating Desktop settings-store) writes and removes credentials concurrently.
			const desktopAuth = AuthStorage.create(realAuthPath);
			desktopAuth.set("openai", { type: "api_key", key: "sk-concurrent-write" });
			desktopAuth.remove("staleProvider");
			expect(desktopAuth.drainErrors()).toEqual([]);

			// Let the network OAuth refresh complete.
			allowRefreshFinish.resolve();
			const [key1, key2] = await Promise.all([refreshPromise1, refreshPromise2]);

			expect(key1).toBe("Bearer fresh-access-token");
			expect(key2).toBe("Bearer fresh-access-token");
			expect(refreshCalls).toBe(1);
			expect(daemonAuth.drainErrors()).toEqual([]);
			expect(lstatSync(symlinkAuthPath).isSymbolicLink()).toBe(true);

			// Both the refreshed OAuth token and concurrent credential mutations are preserved on disk.
			const persisted = JSON.parse(readFileSync(realAuthPath, "utf-8")) as Record<string, unknown>;
			expect(persisted.openai).toEqual({ type: "api_key", key: "sk-concurrent-write" });
			expect(persisted.staleProvider).toBeUndefined();
			expect(persisted[providerId]).toMatchObject({
				type: "oauth",
				access: "fresh-access-token",
				refresh: "rotated-refresh-token",
			});
		});

		test("in-flight OAuth refresh does not resurrect a credential logged out while refreshing", async () => {
			const authPath = join(tempRoot, "auth.json");
			const providerId = `test-oauth-logout-race-${Date.now()}`;
			registeredProviders.push(providerId);

			const refreshStarted = createDeferred<void>();
			const allowRefreshFinish = createDeferred<void>();

			registerOAuthProvider({
				id: providerId,
				name: "Logout Race OAuth",
				async login() {
					throw new Error("unused");
				},
				async refreshToken(credentials) {
					refreshStarted.resolve();
					await allowRefreshFinish.promise;
					return {
						...credentials,
						access: "refreshed-after-logout",
						expires: Date.now() + 600_000,
					};
				},
				getApiKey(credentials) {
					return credentials.access;
				},
			});

			writeFileSync(
				authPath,
				JSON.stringify({
					[providerId]: {
						type: "oauth",
						access: "expired",
						refresh: "r1",
						expires: Date.now() - 10_000,
					},
				}),
				"utf-8",
			);

			const refresher = AuthStorage.create(authPath);
			const refreshPromise = refresher.getApiKey(providerId);
			await refreshStarted.promise;

			// Another process logs out the OAuth provider while refresh is in flight.
			const logoutClient = AuthStorage.create(authPath);
			logoutClient.remove(providerId);
			expect(logoutClient.drainErrors()).toEqual([]);

			allowRefreshFinish.resolve();
			expect(await refreshPromise).toBeUndefined();

			const persisted = JSON.parse(readFileSync(authPath, "utf-8")) as Record<string, unknown>;
			expect(persisted[providerId]).toBeUndefined();
		});

		test("recovers cleanly after a transient ELOCKED load error while still refusing to overwrite malformed JSON", () => {
			let rawContent: string | undefined = JSON.stringify({
				anthropic: { type: "api_key", key: "sk-initial" },
			});
			let failNextLock = true;

			const flakyBackend: AuthStorageBackend = {
				withLock<T>(fn: (current: string | undefined) => { result: T; next?: string }): T {
					if (failNextLock) {
						failNextLock = false;
						throw Object.assign(new Error("Lock file is already being held"), { code: "ELOCKED" });
					}
					const { result, next } = fn(rawContent);
					if (next !== undefined) {
						rawContent = next;
					}
					return result;
				},
				async withLockAsync<T>(
					fn: (current: string | undefined) => Promise<{ result: T; next?: string }>,
				): Promise<T> {
					const { result, next } = await fn(rawContent);
					if (next !== undefined) {
						rawContent = next;
					}
					return result;
				},
			};

			// Initial load hits transient ELOCKED.
			const auth = AuthStorage.fromStorage(flakyBackend);
			expect(auth.drainErrors()).toHaveLength(1);

			// Subsequent write must succeed rather than being permanently latched off.
			auth.set("openai", { type: "api_key", key: "sk-after-transient-lock" });
			expect(auth.drainErrors()).toEqual([]);
			expect(JSON.parse(rawContent!)).toEqual({
				anthropic: { type: "api_key", key: "sk-initial" },
				openai: { type: "api_key", key: "sk-after-transient-lock" },
			});

			// If disk later becomes malformed JSON, writes still refuse to clobber it.
			rawContent = "{corrupt-json";
			auth.set("google", { type: "api_key", key: "sk-should-not-overwrite" });
			expect(rawContent).toBe("{corrupt-json");
			expect(auth.drainErrors()).toHaveLength(1);
		});
	});

	describe("Finding #11: SettingsManager per-field dirty tracking across queued writes", () => {
		test("preserves unpersisted dirty fields when an earlier queued write succeeds and a later one fails", async () => {
			let globalJson: string | undefined = JSON.stringify({ theme: "dark" });
			let writeCall = 0;

			const flakyStorage: SettingsStorage = {
				withLock(scope: SettingsScope, fn: (current: string | undefined) => string | undefined): void {
					if (scope !== "global") {
						fn(undefined);
						return;
					}
					const next = fn(globalJson);
					if (next === undefined) return;
					writeCall += 1;
					if (writeCall === 2) {
						throw Object.assign(new Error("Transient lock contention"), { code: "ELOCKED" });
					}
					globalJson = next;
				},
			};

			const manager = SettingsManager.fromStorage(flakyStorage);

			// Queue two writes synchronously in the same turn.
			manager.setDefaultProvider("anthropic"); // Write 1 -> succeeds
			manager.setDefaultModel("claude-sonnet-4"); // Write 2 -> fails transiently
			await manager.flush();

			expect(manager.drainErrors()).toHaveLength(1);
			expect(JSON.parse(globalJson!)).toEqual({
				theme: "dark",
				defaultProvider: "anthropic",
			});

			// External process edits defaultProvider before the next local mutation.
			globalJson = JSON.stringify({
				theme: "dark",
				defaultProvider: "external-provider",
			});

			// A later mutation must retry the failed defaultModel without clobbering defaultProvider.
			manager.setDefaultThinkingLevel("high"); // Write 3 -> succeeds
			await manager.flush();

			expect(manager.drainErrors()).toEqual([]);
			expect(JSON.parse(globalJson!)).toEqual({
				theme: "dark",
				defaultProvider: "external-provider",
				defaultModel: "claude-sonnet-4",
				defaultThinkingLevel: "high",
			});
		});

		test("tracks versioned repeated mutations to the same field and nested keys across partial failures", async () => {
			let globalJson: string | undefined = JSON.stringify({
				compaction: { enabled: true, keepRecentTokens: 20000 },
				mcpServers: { existing: { url: "https://existing.example" } },
			});
			let writeCall = 0;

			const flakyStorage: SettingsStorage = {
				withLock(scope: SettingsScope, fn: (current: string | undefined) => string | undefined): void {
					if (scope !== "global") {
						fn(undefined);
						return;
					}
					const next = fn(globalJson);
					if (next === undefined) return;
					writeCall += 1;
					if (writeCall === 2) {
						throw new Error("Disk busy on second write");
					}
					globalJson = next;
				},
			};

			const manager = SettingsManager.fromStorage(flakyStorage);

			// Mutate the same field twice in one turn: write 1 writes "a", write 2 fails writing "b".
			manager.setTheme("first-theme");
			manager.setTheme("second-theme");
			await manager.flush();

			expect(manager.drainErrors()).toHaveLength(1);
			expect(JSON.parse(globalJson!).theme).toBe("first-theme");

			// Next mutation must also flush the newer "second-theme" plus nested MCP removal.
			manager.removeGlobalMcpServer("existing");
			await manager.flush();

			expect(manager.drainErrors()).toEqual([]);
			expect(JSON.parse(globalJson!)).toEqual({
				compaction: { enabled: true, keepRecentTokens: 20000 },
				mcpServers: {},
				theme: "second-theme",
			});
		});
	});

	describe("Finding #14: runtimeOverrides survive save, saveProjectSettings, and reload", () => {
		test("preserves non-telemetry runtimeOverrides across mutations and reloads without persisting them", async () => {
			const cwd = join(tempRoot, "project");
			const agentDir = join(tempRoot, "agent");
			mkdirSync(cwd, { recursive: true });
			mkdirSync(agentDir, { recursive: true });

			writeFileSync(
				join(agentDir, "settings.json"),
				JSON.stringify({
					theme: "dark",
					compaction: { keepRecentTokens: 20000 },
					retry: { enabled: true },
				}),
				"utf-8",
			);

			const manager = SettingsManager.create(cwd, agentDir);
			manager.applyOverrides({
				theme: "runtime-theme",
				compaction: { keepRecentTokens: 1234 },
				retry: { enabled: false },
			});

			expect(manager.getTheme()).toBe("runtime-theme");
			expect(manager.getCompactionKeepRecentTokens()).toBe(1234);
			expect(manager.getRetryEnabled()).toBe(false);

			// Global save() must keep runtime overrides active.
			manager.setDefaultModel("claude-sonnet-4");
			expect(manager.getTheme()).toBe("runtime-theme");
			expect(manager.getCompactionKeepRecentTokens()).toBe(1234);
			expect(manager.getRetryEnabled()).toBe(false);

			// Project saveProjectSettings() must keep runtime overrides active.
			manager.setProjectPackages(["pkg-a"]);
			expect(manager.getTheme()).toBe("runtime-theme");
			expect(manager.getCompactionKeepRecentTokens()).toBe(1234);
			expect(manager.getRetryEnabled()).toBe(false);

			// reload() must keep runtime overrides active even when disk changes.
			await manager.flush();
			writeFileSync(
				join(agentDir, "settings.json"),
				JSON.stringify({
					theme: "light",
					defaultModel: "claude-sonnet-4",
					compaction: { keepRecentTokens: 25000 },
					retry: { enabled: true },
				}),
				"utf-8",
			);
			await manager.reload();

			expect(manager.getTheme()).toBe("runtime-theme");
			expect(manager.getCompactionKeepRecentTokens()).toBe(1234);
			expect(manager.getRetryEnabled()).toBe(false);

			// Disk file must retain persisted settings without leaking runtimeOverrides.
			const onDisk = JSON.parse(readFileSync(join(agentDir, "settings.json"), "utf-8")) as Record<string, unknown>;
			expect(onDisk.theme).toBe("light");
		});
	});

	describe("Finding #15: symlinked settings.json & recursive prototype-safe deepMergeSettings", () => {
		test("preserves symlinked global and dangling-symlinked project settings.json on write", async () => {
			const dotfilesDir = join(tempRoot, "dotfiles");
			const agentDir = join(tempRoot, "agent");
			const cwd = join(tempRoot, "project");
			const projectPrimeDir = join(cwd, CONFIG_DIR_NAME);
			mkdirSync(dotfilesDir, { recursive: true });
			mkdirSync(agentDir, { recursive: true });
			mkdirSync(projectPrimeDir, { recursive: true });

			const realGlobalSettings = join(dotfilesDir, "settings.json");
			const symlinkGlobalSettings = join(agentDir, "settings.json");
			writeFileSync(realGlobalSettings, JSON.stringify({ theme: "dark" }), "utf-8");
			symlinkSync(realGlobalSettings, symlinkGlobalSettings);

			const realProjectSettings = join(dotfilesDir, "nested", "project-settings.json");
			const symlinkProjectSettings = join(projectPrimeDir, "settings.json");
			symlinkSync(realProjectSettings, symlinkProjectSettings);

			const storage = new FileSettingsStorage(cwd, agentDir);
			const manager = SettingsManager.fromStorage(storage);

			manager.setTheme("solarized");
			manager.setProjectPackages(["local-pkg"]);
			await manager.flush();

			expect(manager.drainErrors()).toEqual([]);
			expect(lstatSync(symlinkGlobalSettings).isSymbolicLink()).toBe(true);
			expect(readlinkSync(symlinkGlobalSettings)).toBe(realGlobalSettings);
			expect(JSON.parse(readFileSync(realGlobalSettings, "utf-8"))).toEqual({ theme: "solarized" });

			expect(lstatSync(symlinkProjectSettings).isSymbolicLink()).toBe(true);
			expect(readlinkSync(symlinkProjectSettings)).toBe(realProjectSettings);
			expect(JSON.parse(readFileSync(realProjectSettings, "utf-8"))).toEqual({ packages: ["local-pkg"] });
		});

		test("recursively merges nested retry.provider and waitForUsage across global, project, and runtime overrides", () => {
			const manager = SettingsManager.inMemory({
				retry: {
					enabled: true,
					maxRetries: 5,
					provider: {
						timeoutMs: 120_000,
						maxRetryDelayMs: 60_000,
						waitForUsage: {
							pauseUntilReset: false,
							maxWaitMs: 60_000,
							maxParks: 4,
						},
					},
				},
			});

			const cwd = join(tempRoot, "proj-merge");
			const agentDir = join(tempRoot, "agent-merge");
			mkdirSync(join(cwd, CONFIG_DIR_NAME), { recursive: true });
			mkdirSync(agentDir, { recursive: true });

			writeFileSync(join(agentDir, "settings.json"), JSON.stringify(manager.getGlobalSettings()), "utf-8");
			writeFileSync(
				join(cwd, CONFIG_DIR_NAME, "settings.json"),
				JSON.stringify({
					retry: {
						provider: {
							maxRetryDelayMs: 30_000,
							waitForUsage: {
								maxWaitMs: 90_000,
							},
						},
					},
				}),
				"utf-8",
			);

			const loaded = SettingsManager.create(cwd, agentDir);
			loaded.applyOverrides({
				retry: {
					provider: {
						waitForUsage: {
							maxParks: 2,
						},
					},
				},
			});

			expect(loaded.getRetrySettings()).toEqual({
				enabled: true,
				maxRetries: 5,
				baseDelayMs: 2000,
			});
			expect(loaded.getProviderRetrySettings()).toEqual({
				timeoutMs: 120_000,
				maxRetryDelayMs: 30_000,
			});
			expect(loaded.getProviderWaitSettings()).toMatchObject({
				pauseUntilReset: false,
				maxWaitMs: 90_000,
				maxParks: 2,
			});
		});

		test("ignores __proto__, constructor, and prototype keys during recursive settings merge", () => {
			const maliciousGlobal = JSON.parse(
				'{"__proto__":{"pollutedGlobal":true},"retry":{"__proto__":{"pollutedNested":true},"provider":{"timeoutMs":45000}}}',
			);
			const maliciousProject = JSON.parse(
				'{"constructor":{"prototype":{"pollutedCtor":true}},"retry":{"provider":{"maxRetryDelayMs":15000}}}',
			);

			const storage: SettingsStorage = {
				withLock(scope, fn) {
					if (scope === "global") fn(JSON.stringify(maliciousGlobal));
					else fn(JSON.stringify(maliciousProject));
				},
			};

			const manager = SettingsManager.fromStorage(storage);
			manager.applyOverrides(JSON.parse('{"__proto__":{"pollutedOverride":true}}'));

			const probe = {} as Record<string, unknown>;
			expect(probe.pollutedGlobal).toBeUndefined();
			expect(probe.pollutedNested).toBeUndefined();
			expect(probe.pollutedCtor).toBeUndefined();
			expect(probe.pollutedOverride).toBeUndefined();
			expect(manager.getProviderRetrySettings()).toEqual({
				timeoutMs: 45_000,
				maxRetryDelayMs: 15_000,
			});
		});
	});
});
