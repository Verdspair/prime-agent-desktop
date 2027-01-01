import { existsSync, promises as fsp } from "node:fs";
import { dirname, join } from "node:path";
import { AuthStorage } from "../../coding-agent/src/core/auth-storage.js";
import { resolveConfigValueUncached } from "../../coding-agent/src/core/resolve-config-value.js";
import { resolveDesktopAgentDir } from "./desktop-paths.js";
import { BridgeError, isRecord } from "./protocol.js";

export type ProviderAuthStatus = "configured" | "missing" | "unresolved_env" | "command_error";

export interface ProviderAuthDiagnostics {
	authStatus: ProviderAuthStatus;
	authSource: string;
	hasAuthJsonCredential: boolean;
	authJsonCredentialType?: "api_key" | "oauth";
	authJsonShadowsModelsKey: boolean;
	authWarning?: string;
}

export interface DesktopModelCost {
	input: number;
	output: number;
	cacheRead: number;
	cacheWrite: number;
}

export interface DesktopModelDefinition {
	id: string;
	name: string;
	contextWindow: number;
	maxTokens: number;
	reasoning: boolean;
	input: string[];
	api?: string;
	cost?: DesktopModelCost;
	[key: string]: unknown;
}

export interface DesktopProviderInfo extends ProviderAuthDiagnostics {
	id: string;
	providerId: string;
	name: string;
	baseUrl: string;
	apiKey: string;
	api: string;
	headers?: Record<string, string>;
	authHeader?: boolean;
	models: DesktopModelDefinition[];
}

export interface RemoteModelCandidate {
	id: string;
	name: string;
	contextWindow: number;
	maxTokens: number;
	reasoning: boolean;
	input: string[];
	cost?: DesktopModelCost;
}

export interface ResolvedProviderCredential {
	apiKey?: string;
	authSource: string;
	authStatus: ProviderAuthStatus;
	hasAuthJsonCredential: boolean;
	error?: string;
}

export type FetchLike = (
	url: string,
	init?: Record<string, unknown>,
) => Promise<{
	ok: boolean;
	status: number;
	statusText?: string;
	text(): Promise<string>;
}>;

export interface SettingsStoreHooks {
	agentDir?: string;
	refreshCatalog?: () => Promise<void>;
}

export interface SettingsStoreOptions {
	agentDir?: string;
}

const FORBIDDEN_OBJECT_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const TRANSIENT_RENAME_CODES = new Set(["EPERM", "EBUSY", "EACCES"]);
const ENV_VAR_NAME_RE = /^[A-Z][A-Z0-9_]{2,}$/;

let writeChain: Promise<unknown> = Promise.resolve();

export function withSettingsWriteLock<T>(fn: () => Promise<T>): Promise<T> {
	const run = writeChain.then(fn, fn);
	writeChain = run.then(
		() => undefined,
		() => undefined,
	);
	return run;
}

function withWriteLock<T>(fn: () => Promise<T>): Promise<T> {
	return withSettingsWriteLock(fn);
}

export function setByDotPathSafe(obj: Record<string, unknown>, dotPath: string, value: unknown): void {
	const parts = dotPath.split(".").filter(Boolean);
	if (parts.length === 0) return;
	for (const part of parts) {
		if (FORBIDDEN_OBJECT_KEYS.has(part)) {
			throw new BridgeError("invalid_params", `Invalid settings key segment "${part}"`);
		}
	}
	let cur = obj;
	for (let i = 0; i < parts.length - 1; i++) {
		const k = parts[i];
		if (!isRecord(cur[k])) cur[k] = {};
		cur = cur[k] as Record<string, unknown>;
	}
	cur[parts[parts.length - 1]] = value;
}

function effectiveAgentDir(agentDir?: string): string {
	return agentDir?.trim() ? agentDir.trim() : resolveDesktopAgentDir();
}

export function resolveDesktopSettingsPath(agentDir?: string): string {
	return join(effectiveAgentDir(agentDir), "settings.json");
}

export function resolveDesktopModelsPath(agentDir?: string): string {
	return join(effectiveAgentDir(agentDir), "models.json");
}

export function resolveDesktopAuthPath(agentDir?: string): string {
	return join(effectiveAgentDir(agentDir), "auth.json");
}

export async function readJsonRecordWithStatus(
	filePath: string,
): Promise<{ data: Record<string, unknown>; exists: boolean; error?: string }> {
	try {
		const raw = await fsp.readFile(filePath, "utf8");
		const parsed: unknown = JSON.parse(raw);
		if (!isRecord(parsed)) {
			return { data: {}, exists: true, error: `Expected a top-level JSON object in ${filePath}` };
		}
		return { data: parsed, exists: true };
	} catch (err) {
		if ((err as NodeJS.ErrnoException)?.code === "ENOENT") {
			return { data: {}, exists: false };
		}
		const msg = err instanceof Error ? err.message : String(err);
		return { data: {}, exists: true, error: msg };
	}
}

export async function readJsonRecordStrict(filePath: string, label: string): Promise<Record<string, unknown>> {
	const result = await readJsonRecordWithStatus(filePath);
	if (result.error) {
		throw new BridgeError(
			"invalid_config",
			`Refusing to overwrite malformed ${label} (${filePath}): ${result.error}`,
		);
	}
	return result.data;
}

export async function readJsonRecord(filePath: string): Promise<Record<string, unknown>> {
	const result = await readJsonRecordWithStatus(filePath);
	if (result.error) {
		process.stderr.write(`[gui-host] failed to read JSON ${filePath}: ${result.error}\n`);
	}
	return result.data;
}

export async function writeJsonAtomic(filePath: string, value: unknown, options?: { mode?: number }): Promise<void> {
	const isPosix = process.platform !== "win32";
	const mode = options?.mode ?? 0o600;
	await fsp.mkdir(dirname(filePath), { recursive: true, ...(isPosix ? { mode: 0o700 } : {}) });
	const tmp = `${filePath}.${process.pid}.${Date.now()}.${Math.random().toString(36).slice(2, 8)}.tmp`;
	const payload = `${JSON.stringify(value, null, 2)}\n`;
	try {
		if (isPosix) {
			await fsp.writeFile(tmp, payload, { encoding: "utf8", mode });
			await fsp.chmod(tmp, mode);
		} else {
			await fsp.writeFile(tmp, payload, "utf8");
		}
		for (let attempt = 0; ; attempt++) {
			try {
				await fsp.rename(tmp, filePath);
				return;
			} catch (err) {
				const code = (err as NodeJS.ErrnoException)?.code;
				if (code && TRANSIENT_RENAME_CODES.has(code) && attempt < 3) {
					await new Promise((res) => setTimeout(res, 25 * (1 << attempt)));
					continue;
				}
				throw err;
			}
		}
	} catch (err) {
		await fsp.unlink(tmp).catch(() => undefined);
		throw err;
	}
}

export function looksLikeEnvVarName(value: string): boolean {
	const trimmed = value.trim();
	if (!trimmed || trimmed.startsWith("!") || trimmed.startsWith("sk-") || /^bearer\s+/i.test(trimmed)) {
		return false;
	}
	return ENV_VAR_NAME_RE.test(trimmed);
}

async function openAuthStorageReadOnly(
	agentDir?: string,
): Promise<{ storage: AuthStorage; authPath: string; error?: string }> {
	const authPath = resolveDesktopAuthPath(agentDir);
	if (!existsSync(authPath)) {
		return { storage: AuthStorage.inMemory({}), authPath };
	}
	const status = await readJsonRecordWithStatus(authPath);
	if (status.error) {
		return {
			storage: AuthStorage.inMemory({}),
			authPath,
			error: `Malformed auth.json (${authPath}): ${status.error}`,
		};
	}
	return { storage: AuthStorage.create(authPath), authPath };
}

function asPositiveInt(value: unknown, fallback: number): number {
	const n = typeof value === "number" ? value : typeof value === "string" && value.trim() ? Number(value) : NaN;
	if (!Number.isFinite(n) || n <= 0) return fallback;
	return Math.floor(n);
}

function asNonNegativeNumber(value: unknown): number | undefined {
	const n = typeof value === "number" ? value : typeof value === "string" && value.trim() ? Number(value) : NaN;
	if (!Number.isFinite(n) || n < 0) return undefined;
	return n;
}

function normalizeInput(value: unknown): string[] {
	if (Array.isArray(value)) {
		const items = value.filter((v): v is string => v === "text" || v === "image");
		if (items.length) return [...new Set(items)];
	}
	return ["text"];
}

function normalizeHeadersRecord(raw: unknown): Record<string, string> | undefined {
	if (!isRecord(raw)) return undefined;
	const out: Record<string, string> = {};
	for (const [k, v] of Object.entries(raw)) {
		const key = k.trim();
		if (!key || FORBIDDEN_OBJECT_KEYS.has(key)) continue;
		if (typeof v === "string") {
			out[key] = v;
		}
	}
	return Object.keys(out).length > 0 ? out : undefined;
}

function validateHeadersParam(raw: unknown): Record<string, string> | undefined {
	if (raw === null) return undefined;
	if (!isRecord(raw)) {
		throw new BridgeError("invalid_params", "headers must be a JSON object of string key-value pairs");
	}
	const out: Record<string, string> = {};
	for (const [k, v] of Object.entries(raw)) {
		const key = k.trim();
		if (!key) continue;
		if (FORBIDDEN_OBJECT_KEYS.has(key)) {
			throw new BridgeError("invalid_params", `Invalid header name "${key}"`);
		}
		if (typeof v !== "string") {
			throw new BridgeError("invalid_params", `Header "${key}" value must be a string`);
		}
		out[key] = v;
	}
	return Object.keys(out).length > 0 ? out : undefined;
}

function normalizeModel(raw: unknown, fallbackApi?: string): DesktopModelDefinition | null {
	if (!isRecord(raw) || typeof raw.id !== "string" || !raw.id.trim()) return null;
	const id = raw.id.trim();
	return {
		...raw,
		id,
		name: typeof raw.name === "string" && raw.name.trim() ? raw.name.trim() : id,
		...(typeof raw.api === "string" && raw.api.trim()
			? { api: raw.api.trim() }
			: fallbackApi
				? { api: fallbackApi }
				: {}),
		reasoning: typeof raw.reasoning === "boolean" ? raw.reasoning : false,
		input: normalizeInput(raw.input),
		contextWindow: asPositiveInt(raw.contextWindow, 128_000),
		maxTokens: asPositiveInt(raw.maxTokens, 8_192),
	};
}

export function inspectProviderAuth(
	providerId: string,
	modelsJsonApiKey: string,
	authStorage: AuthStorage,
): ProviderAuthDiagnostics {
	const storedCred = providerId ? authStorage.get(providerId) : undefined;
	const hasAuthJsonCredential = Boolean(storedCred && (storedCred.type === "api_key" || storedCred.type === "oauth"));
	const authJsonCredentialType =
		storedCred && (storedCred.type === "api_key" || storedCred.type === "oauth") ? storedCred.type : undefined;
	const mKey = modelsJsonApiKey.trim();
	const modelsKeyHasEffectiveValue =
		mKey.length > 0 && (!looksLikeEnvVarName(mKey) || Boolean(process.env[mKey]?.trim()));

	const storageStatus = providerId ? authStorage.getAuthStatus(providerId) : { configured: false };
	// Prime Inference prioritizes PRIME_API_KEY env var over auth.json (matches AuthStorage).
	if (providerId === "prime-inference" && storageStatus.source === "environment") {
		return {
			authStatus: "configured",
			authSource: `env: ${storageStatus.label ?? "PRIME_API_KEY"}`,
			hasAuthJsonCredential,
			...(authJsonCredentialType ? { authJsonCredentialType } : {}),
			authJsonShadowsModelsKey: false,
		};
	}

	if (storedCred?.type === "api_key") {
		const rawKey = storedCred.key.trim();
		const shadows = modelsKeyHasEffectiveValue && mKey !== rawKey;
		if (!rawKey) {
			return {
				authStatus: "missing",
				authSource: "none",
				hasAuthJsonCredential: true,
				authJsonCredentialType: "api_key",
				authJsonShadowsModelsKey: false,
				authWarning: `auth.json entry for "${providerId}" has an empty key.`,
			};
		}
		if (rawKey.startsWith("!")) {
			return {
				authStatus: "configured",
				authSource: "auth.json (api_key)",
				hasAuthJsonCredential: true,
				authJsonCredentialType: "api_key",
				authJsonShadowsModelsKey: shadows,
				...(shadows ? { authWarning: "auth.json credential takes precedence over models.json apiKey." } : {}),
			};
		}
		const envVal = process.env[rawKey];
		if (envVal !== undefined) {
			if (envVal.trim()) {
				return {
					authStatus: "configured",
					authSource: "auth.json (api_key)",
					hasAuthJsonCredential: true,
					authJsonCredentialType: "api_key",
					authJsonShadowsModelsKey: shadows,
					...(shadows ? { authWarning: "auth.json credential takes precedence over models.json apiKey." } : {}),
				};
			}
			return {
				authStatus: "unresolved_env",
				authSource: `auth.json (env: ${rawKey})`,
				hasAuthJsonCredential: true,
				authJsonCredentialType: "api_key",
				authJsonShadowsModelsKey: shadows,
				authWarning: `auth.json references empty environment variable "${rawKey}".`,
			};
		}
		if (looksLikeEnvVarName(rawKey)) {
			return {
				authStatus: "unresolved_env",
				authSource: `auth.json (env: ${rawKey})`,
				hasAuthJsonCredential: true,
				authJsonCredentialType: "api_key",
				authJsonShadowsModelsKey: shadows,
				authWarning: `auth.json references unset environment variable "${rawKey}".`,
			};
		}
		return {
			authStatus: "configured",
			authSource: "auth.json (api_key)",
			hasAuthJsonCredential: true,
			authJsonCredentialType: "api_key",
			authJsonShadowsModelsKey: shadows,
			...(shadows ? { authWarning: "auth.json credential takes precedence over models.json apiKey." } : {}),
		};
	}

	if (storedCred?.type === "oauth") {
		const shadows = modelsKeyHasEffectiveValue;
		return {
			authStatus: "configured",
			authSource: "auth.json (oauth)",
			hasAuthJsonCredential: true,
			authJsonCredentialType: "oauth",
			authJsonShadowsModelsKey: shadows,
			...(shadows ? { authWarning: "auth.json OAuth credential takes precedence over models.json apiKey." } : {}),
		};
	}

	if (storageStatus.source === "environment") {
		return {
			authStatus: "configured",
			authSource: `env: ${storageStatus.label ?? providerId}`,
			hasAuthJsonCredential: false,
			authJsonShadowsModelsKey: false,
		};
	}

	if (!mKey) {
		return {
			authStatus: "missing",
			authSource: "none",
			hasAuthJsonCredential: false,
			authJsonShadowsModelsKey: false,
		};
	}

	if (mKey.startsWith("!")) {
		return {
			authStatus: "configured",
			authSource: "command",
			hasAuthJsonCredential: false,
			authJsonShadowsModelsKey: false,
		};
	}

	const envVal = process.env[mKey];
	if (envVal !== undefined) {
		if (envVal.trim()) {
			return {
				authStatus: "configured",
				authSource: `env: ${mKey}`,
				hasAuthJsonCredential: false,
				authJsonShadowsModelsKey: false,
			};
		}
		return {
			authStatus: "unresolved_env",
			authSource: `env: ${mKey}`,
			hasAuthJsonCredential: false,
			authJsonShadowsModelsKey: false,
			authWarning: `Environment variable "${mKey}" is set but empty.`,
		};
	}

	if (looksLikeEnvVarName(mKey)) {
		return {
			authStatus: "unresolved_env",
			authSource: `env: ${mKey}`,
			hasAuthJsonCredential: false,
			authJsonShadowsModelsKey: false,
			authWarning: `Environment variable "${mKey}" is not set.`,
		};
	}

	return {
		authStatus: "configured",
		authSource: "literal",
		hasAuthJsonCredential: false,
		authJsonShadowsModelsKey: false,
	};
}

export async function resolveProviderCredential(params: {
	providerId?: string;
	apiKeyInput?: string;
	storedApiKey?: string;
	agentDir?: string;
}): Promise<ResolvedProviderCredential> {
	const providerId = params.providerId?.trim() ?? "";
	const trimmedInput = typeof params.apiKeyInput === "string" ? params.apiKeyInput.trim() : "";
	const trimmedStored = typeof params.storedApiKey === "string" ? params.storedApiKey.trim() : "";
	const isEditedOverride = trimmedInput.length > 0 && trimmedInput !== trimmedStored;

	const { storage: authStorage, error: authLoadError } = await openAuthStorageReadOnly(params.agentDir);
	const storedCred = providerId ? authStorage.get(providerId) : undefined;
	const hasAuthJsonCredential = Boolean(storedCred && (storedCred.type === "api_key" || storedCred.type === "oauth"));

	const resolveFromAuthStorage = async (): Promise<ResolvedProviderCredential | undefined> => {
		if (!providerId) return undefined;

		// Prime Inference prioritizes PRIME_API_KEY env var over auth.json.
		if (providerId === "prime-inference") {
			const status = authStorage.getAuthStatus(providerId);
			if (status.source === "environment") {
				const res = await authStorage.getApiKeyWithSourceToken(providerId, { includeFallback: false });
				if (res.apiKey) {
					return {
						apiKey: res.apiKey,
						authSource: `env: ${status.label ?? "PRIME_API_KEY"}`,
						authStatus: "configured",
						hasAuthJsonCredential,
					};
				}
			}
		}

		if (storedCred?.type === "api_key") {
			const rawKey = storedCred.key.trim();
			if (!rawKey) {
				return {
					authSource: "auth.json (api_key)",
					authStatus: "missing",
					hasAuthJsonCredential: true,
					error: `auth.json entry for "${providerId}" has an empty API key.`,
				};
			}
			if (rawKey.startsWith("!")) {
				const cmdVal = resolveConfigValueUncached(rawKey);
				if (cmdVal) {
					return {
						apiKey: cmdVal,
						authSource: "auth.json (api_key)",
						authStatus: "configured",
						hasAuthJsonCredential: true,
					};
				}
				return {
					authSource: "auth.json (api_key)",
					authStatus: "command_error",
					hasAuthJsonCredential: true,
					error: `auth.json command "${rawKey.slice(1)}" for "${providerId}" did not output an API key.`,
				};
			}
			const envVal = process.env[rawKey];
			if (envVal !== undefined) {
				if (envVal.trim()) {
					return {
						apiKey: envVal,
						authSource: "auth.json (api_key)",
						authStatus: "configured",
						hasAuthJsonCredential: true,
					};
				}
				return {
					authSource: `auth.json (env: ${rawKey})`,
					authStatus: "unresolved_env",
					hasAuthJsonCredential: true,
					error: `auth.json entry for "${providerId}" references empty environment variable "${rawKey}".`,
				};
			}
			if (looksLikeEnvVarName(rawKey)) {
				return {
					authSource: `auth.json (env: ${rawKey})`,
					authStatus: "unresolved_env",
					hasAuthJsonCredential: true,
					error: `auth.json entry for "${providerId}" references unset environment variable "${rawKey}".`,
				};
			}
			return {
				apiKey: rawKey,
				authSource: "auth.json (api_key)",
				authStatus: "configured",
				hasAuthJsonCredential: true,
			};
		}

		if (storedCred?.type === "oauth") {
			const res = await authStorage.getApiKeyWithSourceToken(providerId, { includeFallback: false });
			if (res.apiKey) {
				return {
					apiKey: res.apiKey,
					authSource: "auth.json (oauth)",
					authStatus: "configured",
					hasAuthJsonCredential: true,
				};
			}
			// Fallback for custom OAuth providers not in pi-ai's built-in OAuth registry.
			const access = typeof storedCred.access === "string" ? storedCred.access.trim() : "";
			const unexpired = typeof storedCred.expires !== "number" || Date.now() < storedCred.expires;
			if (access && unexpired) {
				return {
					apiKey: access,
					authSource: "auth.json (oauth)",
					authStatus: "configured",
					hasAuthJsonCredential: true,
				};
			}
			return {
				authSource: "auth.json (oauth)",
				authStatus: "missing",
				hasAuthJsonCredential: true,
				error: `OAuth credential in auth.json for "${providerId}" is expired or could not be refreshed.`,
			};
		}

		// Built-in provider env var via AuthStorage (e.g. OPENAI_API_KEY, ANTHROPIC_API_KEY).
		const envStatus = authStorage.getAuthStatus(providerId);
		if (envStatus.source === "environment") {
			const res = await authStorage.getApiKeyWithSourceToken(providerId, { includeFallback: false });
			if (res.apiKey) {
				return {
					apiKey: res.apiKey,
					authSource: `env: ${envStatus.label ?? providerId}`,
					authStatus: "configured",
					hasAuthJsonCredential,
				};
			}
		}

		return undefined;
	};

	const resolveRawConfigKey = async (
		val: string,
		allowAuthJsonFallbackForUnsetEnv: boolean,
	): Promise<ResolvedProviderCredential> => {
		if (!val) {
			if (authLoadError) {
				return {
					authSource: "none",
					authStatus: "missing",
					hasAuthJsonCredential: false,
					error: authLoadError,
				};
			}
			return {
				authSource: "none",
				authStatus: "missing",
				hasAuthJsonCredential,
			};
		}
		if (val.startsWith("!")) {
			const cmdVal = resolveConfigValueUncached(val);
			if (cmdVal) {
				return {
					apiKey: cmdVal,
					authSource: "command",
					authStatus: "configured",
					hasAuthJsonCredential,
				};
			}
			return {
				authSource: "command",
				authStatus: "command_error",
				hasAuthJsonCredential,
				error: `Shell command "${val.slice(1)}" did not output an API key.`,
			};
		}
		const envVal = process.env[val];
		if (envVal !== undefined) {
			if (envVal.trim()) {
				return {
					apiKey: envVal,
					authSource: `env: ${val}`,
					authStatus: "configured",
					hasAuthJsonCredential,
				};
			}
			return {
				authSource: `env: ${val}`,
				authStatus: "unresolved_env",
				hasAuthJsonCredential,
				error: `Environment variable "${val}" is set but empty. Set ${val}, paste a literal API key, or store a key in auth.json.`,
			};
		}
		if (looksLikeEnvVarName(val)) {
			if (allowAuthJsonFallbackForUnsetEnv && hasAuthJsonCredential) {
				const fromStorage = await resolveFromAuthStorage();
				if (fromStorage) return fromStorage;
			}
			const provSuffix = providerId ? ` for "${providerId}"` : "";
			const authErrSuffix = authLoadError ? ` (${authLoadError})` : "";
			return {
				authSource: `env: ${val}`,
				authStatus: "unresolved_env",
				hasAuthJsonCredential,
				error: `Environment variable "${val}" is not set (and no credential found in auth.json${provSuffix})${authErrSuffix}. Set ${val}, paste a literal API key, or store a key in auth.json.`,
			};
		}
		return {
			apiKey: val,
			authSource: "literal",
			authStatus: "configured",
			hasAuthJsonCredential,
		};
	};

	if (isEditedOverride) {
		return resolveRawConfigKey(trimmedInput, true);
	}

	const fromStorage = await resolveFromAuthStorage();
	if (fromStorage) return fromStorage;

	const effectiveKey = trimmedInput || trimmedStored;
	return resolveRawConfigKey(effectiveKey, false);
}

function normalizeProvider(id: string, raw: unknown, authStorage?: AuthStorage): DesktopProviderInfo {
	const obj = isRecord(raw) ? raw : {};
	const modelsRaw = Array.isArray(obj.models) ? obj.models : [];
	const api = typeof obj.api === "string" && obj.api.trim() ? obj.api.trim() : "openai-completions";
	const models = modelsRaw.map((m) => normalizeModel(m, api)).filter((m): m is DesktopModelDefinition => m !== null);
	const apiKey = typeof obj.apiKey === "string" ? obj.apiKey : "";
	const headers = normalizeHeadersRecord(obj.headers);
	const authHeader = typeof obj.authHeader === "boolean" ? obj.authHeader : undefined;
	const diagnostics = authStorage
		? inspectProviderAuth(id, apiKey, authStorage)
		: {
				authStatus: (apiKey.trim() ? "configured" : "missing") as ProviderAuthStatus,
				authSource: apiKey.trim() ? "literal" : "none",
				hasAuthJsonCredential: false,
				authJsonShadowsModelsKey: false,
			};
	return {
		id,
		providerId: id,
		name: typeof obj.name === "string" && obj.name.trim() ? obj.name.trim() : id,
		baseUrl: typeof obj.baseUrl === "string" ? obj.baseUrl.trim() : "",
		apiKey,
		api,
		...(headers ? { headers } : {}),
		...(authHeader !== undefined ? { authHeader } : {}),
		models,
		...diagnostics,
	};
}

async function readProvidersMap(agentDir?: string): Promise<Record<string, unknown>> {
	const data = await readJsonRecord(resolveDesktopModelsPath(agentDir));
	return isRecord(data.providers) ? { ...data.providers } : {};
}

async function readSettingsRecord(agentDir?: string): Promise<Record<string, unknown>> {
	return readJsonRecord(resolveDesktopSettingsPath(agentDir));
}

async function notifyCatalogRefresh(hooks?: SettingsStoreHooks): Promise<boolean> {
	if (!hooks?.refreshCatalog) return false;
	try {
		await hooks.refreshCatalog();
		return true;
	} catch {
		return false;
	}
}

export async function listProviders(options?: SettingsStoreOptions): Promise<{
	providers: DesktopProviderInfo[];
	defaultProvider: string;
	defaultModel: string;
	modelsPath: string;
	settingsPath: string;
	authPath: string;
	agentDir: string;
	configError?: string;
}> {
	const agentDir = effectiveAgentDir(options?.agentDir);
	const modelsPath = resolveDesktopModelsPath(agentDir);
	const settingsPath = resolveDesktopSettingsPath(agentDir);
	const modelsStatus = await readJsonRecordWithStatus(modelsPath);
	const map = isRecord(modelsStatus.data.providers) ? { ...modelsStatus.data.providers } : {};
	const settingsStatus = await readJsonRecordWithStatus(settingsPath);
	const settings = settingsStatus.data;
	const { storage: authStorage, authPath, error: authError } = await openAuthStorageReadOnly(agentDir);

	const providers = Object.entries(map).map(([id, raw]) => normalizeProvider(id, raw, authStorage));
	const errors = [
		modelsStatus.error ? `models.json: ${modelsStatus.error}` : undefined,
		settingsStatus.error ? `settings.json: ${settingsStatus.error}` : undefined,
		authError,
	].filter((e): e is string => Boolean(e));

	return {
		providers,
		defaultProvider: typeof settings.defaultProvider === "string" ? settings.defaultProvider : "",
		defaultModel: typeof settings.defaultModel === "string" ? settings.defaultModel : "",
		modelsPath,
		settingsPath,
		authPath,
		agentDir,
		...(errors.length > 0 ? { configError: errors.join("; ") } : {}),
	};
}

export function validateProviderId(value: unknown): string {
	if (typeof value !== "string" || !value.trim()) {
		throw new BridgeError("invalid_params", "providerId is required and must be a non-empty string");
	}
	const id = value.trim();
	if (/[\r\n\0]/.test(id)) {
		throw new BridgeError("invalid_params", "providerId must not contain newlines");
	}
	if (FORBIDDEN_OBJECT_KEYS.has(id)) {
		throw new BridgeError("invalid_params", `providerId "${id}" is reserved`);
	}
	return id;
}

export function setProviderAuth(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const agentDir = effectiveAgentDir(hooks?.agentDir);
		const providerId = validateProviderId(params.providerId ?? params.id);
		const apiKey = typeof params.apiKey === "string" ? params.apiKey.trim() : "";
		if (!apiKey) {
			throw new BridgeError("invalid_params", "apiKey is required to store a credential in auth.json");
		}
		const authPath = resolveDesktopAuthPath(agentDir);
		await readJsonRecordStrict(authPath, "auth.json");
		const authStorage = AuthStorage.create(authPath);
		authStorage.set(providerId, { type: "api_key", key: apiKey });

		const modelsPath = resolveDesktopModelsPath(agentDir);
		const modelsDoc = await readJsonRecord(modelsPath);
		const providersMap = isRecord(modelsDoc.providers) ? modelsDoc.providers : {};
		const provider = isRecord(providersMap[providerId])
			? normalizeProvider(providerId, providersMap[providerId], authStorage)
			: undefined;

		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			providerId,
			authPath,
			...(provider ? { provider } : {}),
			auth: inspectProviderAuth(providerId, provider?.apiKey ?? "", authStorage),
			catalogRefreshed,
		};
	});
}

export function clearProviderAuth(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const agentDir = effectiveAgentDir(hooks?.agentDir);
		const providerId = validateProviderId(params.providerId ?? params.id);
		const authPath = resolveDesktopAuthPath(agentDir);
		if (existsSync(authPath)) {
			await readJsonRecordStrict(authPath, "auth.json");
			const authStorage = AuthStorage.create(authPath);
			authStorage.remove(providerId);
		}
		const { storage: updatedAuth } = await openAuthStorageReadOnly(agentDir);
		const modelsPath = resolveDesktopModelsPath(agentDir);
		const modelsDoc = await readJsonRecord(modelsPath);
		const providersMap = isRecord(modelsDoc.providers) ? modelsDoc.providers : {};
		const provider = isRecord(providersMap[providerId])
			? normalizeProvider(providerId, providersMap[providerId], updatedAuth)
			: undefined;

		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			cleared: providerId,
			authPath,
			...(provider ? { provider } : {}),
			auth: inspectProviderAuth(providerId, provider?.apiKey ?? "", updatedAuth),
			catalogRefreshed,
		};
	});
}

export function upsertProvider(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const agentDir = effectiveAgentDir(hooks?.agentDir);
		const providerId = validateProviderId(params.providerId ?? params.id);
		const previousProviderIdRaw =
			typeof params.previousProviderId === "string" && params.previousProviderId.trim()
				? validateProviderId(params.previousProviderId)
				: undefined;
		const isRename = Boolean(previousProviderIdRaw && previousProviderIdRaw !== providerId);

		const modelsPath = resolveDesktopModelsPath(agentDir);
		const settingsPath = resolveDesktopSettingsPath(agentDir);
		const authPath = resolveDesktopAuthPath(agentDir);

		const modelsDoc = await readJsonRecordStrict(modelsPath, "models.json");
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};

		let prev: Record<string, unknown>;
		if (isRename && previousProviderIdRaw) {
			if (!isRecord(providersMap[previousProviderIdRaw])) {
				throw new BridgeError("not_found", `Provider "${previousProviderIdRaw}" not found in models.json`);
			}
			if (providersMap[providerId] !== undefined) {
				throw new BridgeError("invalid_params", `Provider "${providerId}" already exists in models.json`);
			}
			prev = providersMap[previousProviderIdRaw] as Record<string, unknown>;
		} else {
			prev = isRecord(providersMap[providerId]) ? (providersMap[providerId] as Record<string, unknown>) : {};
		}
		const prevModels = Array.isArray(prev.models) ? prev.models : [];

		const name =
			typeof params.name === "string" && params.name.trim()
				? params.name.trim()
				: typeof prev.name === "string" && prev.name.trim() && !isRename
					? prev.name
					: providerId;
		const api =
			typeof params.api === "string" && params.api.trim()
				? params.api.trim()
				: typeof prev.api === "string" && prev.api.trim()
					? prev.api
					: "openai-completions";

		const models =
			params.models !== undefined && Array.isArray(params.models)
				? params.models.map((m) => normalizeModel(m, api)).filter((m): m is DesktopModelDefinition => m !== null)
				: prevModels;

		const nextProvider: Record<string, unknown> = { ...prev };
		nextProvider.name = name;
		nextProvider.api = api;
		nextProvider.models = models;

		if (params.baseUrl !== undefined) {
			const baseUrl = typeof params.baseUrl === "string" ? params.baseUrl.trim().replace(/\/+$/, "") : "";
			if (baseUrl) nextProvider.baseUrl = baseUrl;
			else delete nextProvider.baseUrl;
		} else if (typeof prev.baseUrl === "string") {
			const normalizedBase = prev.baseUrl.trim().replace(/\/+$/, "");
			if (normalizedBase) nextProvider.baseUrl = normalizedBase;
			else delete nextProvider.baseUrl;
		}

		const saveToAuthJson = params.saveToAuthJson === true;
		const clearAuthJson = params.clearAuthJson === true;
		const authSecretParam =
			typeof params.authApiKey === "string"
				? params.authApiKey.trim()
				: saveToAuthJson && typeof params.apiKey === "string"
					? params.apiKey.trim()
					: "";

		if (saveToAuthJson && !authSecretParam) {
			throw new BridgeError("invalid_params", "apiKey or authApiKey is required when saveToAuthJson is true");
		}

		if (params.apiKey !== undefined && !(saveToAuthJson && params.authApiKey === undefined)) {
			const apiKey = params.apiKey === null ? "" : String(params.apiKey).trim();
			if (apiKey) nextProvider.apiKey = apiKey;
			else delete nextProvider.apiKey;
		} else if (saveToAuthJson && params.authApiKey === undefined) {
			// When saving the key directly into auth.json, keep an existing env-var placeholder
			// in models.json (if present) rather than duplicating a literal secret into models.json.
			if (typeof prev.apiKey === "string" && looksLikeEnvVarName(prev.apiKey)) {
				nextProvider.apiKey = prev.apiKey;
			} else {
				delete nextProvider.apiKey;
			}
		}

		if (params.headers !== undefined) {
			const validatedHeaders = validateHeadersParam(params.headers);
			if (validatedHeaders) nextProvider.headers = validatedHeaders;
			else delete nextProvider.headers;
		}

		if (params.authHeader !== undefined) {
			if (typeof params.authHeader === "boolean") {
				nextProvider.authHeader = params.authHeader;
			} else if (params.authHeader === null) {
				delete nextProvider.authHeader;
			} else {
				throw new BridgeError("invalid_params", "authHeader must be a boolean or null");
			}
		}

		// Perform auth.json validation/mutations before writing models.json so failures don't leave partial state.
		const needsAuthMutation = saveToAuthJson || clearAuthJson || (isRename && existsSync(authPath));
		if (needsAuthMutation) {
			await readJsonRecordStrict(authPath, "auth.json");
		}

		if (isRename && previousProviderIdRaw) {
			delete providersMap[previousProviderIdRaw];
		}
		providersMap[providerId] = nextProvider;
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		if (needsAuthMutation) {
			if (isRename && previousProviderIdRaw && existsSync(authPath)) {
				const authStorage = AuthStorage.create(authPath);
				const oldCred = authStorage.get(previousProviderIdRaw);
				if (oldCred && !authStorage.get(providerId)) {
					authStorage.set(providerId, oldCred);
				}
				if (oldCred) {
					authStorage.remove(previousProviderIdRaw);
				}
			}
			if (clearAuthJson && existsSync(authPath)) {
				const authStorage = AuthStorage.create(authPath);
				authStorage.remove(providerId);
			}
			if (saveToAuthJson && authSecretParam) {
				const authStorage = AuthStorage.create(authPath);
				authStorage.set(providerId, { type: "api_key", key: authSecretParam });
			}
		}

		const settings = await readJsonRecordStrict(settingsPath, "settings.json");
		let settingsChanged = false;
		const allIds = Object.keys(providersMap);
		const curDefaultProvider = typeof settings.defaultProvider === "string" ? settings.defaultProvider : "";
		if (isRename && previousProviderIdRaw && curDefaultProvider === previousProviderIdRaw) {
			settings.defaultProvider = providerId;
			settingsChanged = true;
		}
		const effectiveDefaultProvider = typeof settings.defaultProvider === "string" ? settings.defaultProvider : "";
		const shouldAdopt =
			!effectiveDefaultProvider || !providersMap[effectiveDefaultProvider] || params.setDefault === true;
		let nextDefaultProvider = effectiveDefaultProvider;
		if (shouldAdopt && allIds.includes(providerId)) {
			nextDefaultProvider = providerId;
			settings.defaultProvider = providerId;
			settingsChanged = true;
		}
		const curDefaultModel = typeof settings.defaultModel === "string" ? settings.defaultModel : "";
		const activeProviderModels = normalizeProvider(
			nextDefaultProvider || providerId,
			providersMap[nextDefaultProvider || providerId],
		).models;
		if (!curDefaultModel && activeProviderModels.length > 0) {
			settings.defaultModel = activeProviderModels[0].id;
			settingsChanged = true;
		}
		if (settingsChanged || !Object.keys(settings).length) {
			await writeJsonAtomic(settingsPath, settings);
		}

		const { storage: authStorage } = await openAuthStorageReadOnly(agentDir);
		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			...(isRename && previousProviderIdRaw ? { renamedFrom: previousProviderIdRaw } : {}),
			provider: normalizeProvider(providerId, providersMap[providerId], authStorage),
			defaultProvider: typeof settings.defaultProvider === "string" ? settings.defaultProvider : "",
			defaultModel: typeof settings.defaultModel === "string" ? settings.defaultModel : "",
			catalogRefreshed,
		};
	});
}

export function deleteProvider(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const agentDir = effectiveAgentDir(hooks?.agentDir);
		const providerId = validateProviderId(params.providerId ?? params.id);
		const modelsPath = resolveDesktopModelsPath(agentDir);
		const settingsPath = resolveDesktopSettingsPath(agentDir);
		const modelsDoc = await readJsonRecordStrict(modelsPath, "models.json");
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};
		delete providersMap[providerId];
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		if (params.clearAuthJson === true) {
			const authPath = resolveDesktopAuthPath(agentDir);
			if (existsSync(authPath)) {
				await readJsonRecordStrict(authPath, "auth.json");
				AuthStorage.create(authPath).remove(providerId);
			}
		}

		const settings = await readJsonRecordStrict(settingsPath, "settings.json");
		let settingsChanged = false;
		const remainingIds = Object.keys(providersMap);
		if (settings.defaultProvider === providerId) {
			const fallback = remainingIds[0] ?? "";
			if (fallback) {
				settings.defaultProvider = fallback;
				const fallbackModels = normalizeProvider(fallback, providersMap[fallback]).models;
				if (fallbackModels.length) settings.defaultModel = fallbackModels[0].id;
				else delete settings.defaultModel;
			} else {
				delete settings.defaultProvider;
				delete settings.defaultModel;
			}
			settingsChanged = true;
		}
		if (settingsChanged) {
			await writeJsonAtomic(settingsPath, settings);
		}
		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			deleted: providerId,
			defaultProvider: typeof settings.defaultProvider === "string" ? settings.defaultProvider : "",
			defaultModel: typeof settings.defaultModel === "string" ? settings.defaultModel : "",
			catalogRefreshed,
		};
	});
}

function buildModelRecord(
	raw: Record<string, unknown>,
	providerApi: string,
	existing?: DesktopModelDefinition,
): DesktopModelDefinition {
	const id = typeof raw.id === "string" ? raw.id.trim() : "";
	if (!id) throw new BridgeError("invalid_params", "model.id is required");

	const merged: Record<string, unknown> = { ...(existing ?? {}), ...raw };
	delete merged.previousModelId;

	const name =
		typeof raw.name === "string" && raw.name.trim()
			? raw.name.trim()
			: existing && existing.id === id && existing.name
				? existing.name
				: id;

	let api: string | undefined;
	if (raw.api === null || raw.api === "") {
		api = providerApi;
	} else if (typeof raw.api === "string" && raw.api.trim()) {
		api = raw.api.trim();
	} else if (existing?.api) {
		api = existing.api;
	} else {
		api = providerApi;
	}

	const contextWindow =
		raw.contextWindow !== undefined
			? asPositiveInt(raw.contextWindow, existing?.contextWindow ?? 128_000)
			: (existing?.contextWindow ?? 128_000);
	const maxTokens =
		raw.maxTokens !== undefined
			? asPositiveInt(raw.maxTokens, existing?.maxTokens ?? 8_192)
			: (existing?.maxTokens ?? 8_192);
	const reasoning = typeof raw.reasoning === "boolean" ? raw.reasoning : (existing?.reasoning ?? false);
	const input = raw.input !== undefined ? normalizeInput(raw.input) : normalizeInput(existing?.input);

	return {
		...merged,
		id,
		name,
		api,
		contextWindow,
		maxTokens,
		reasoning,
		input,
	};
}

export function upsertModels(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const agentDir = effectiveAgentDir(hooks?.agentDir);
		const providerId = validateProviderId(params.providerId);
		const rawModels: unknown[] = Array.isArray(params.models)
			? params.models
			: isRecord(params.model)
				? [params.model]
				: [];
		if (rawModels.length === 0) {
			throw new BridgeError("invalid_params", "model or non-empty models array is required");
		}
		for (const item of rawModels) {
			if (!isRecord(item)) throw new BridgeError("invalid_params", "Each model must be an object");
		}

		const modelsPath = resolveDesktopModelsPath(agentDir);
		const modelsDoc = await readJsonRecordStrict(modelsPath, "models.json");
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};
		const existing = isRecord(providersMap[providerId])
			? (providersMap[providerId] as Record<string, unknown>)
			: undefined;
		if (!existing) {
			throw new BridgeError("not_found", `Provider "${providerId}" not found in models.json`);
		}
		const providerApi =
			typeof existing.api === "string" && existing.api.trim() ? existing.api.trim() : "openai-completions";
		const nextModels = (Array.isArray(existing.models) ? existing.models : [])
			.map((m) => normalizeModel(m, providerApi))
			.filter((m): m is DesktopModelDefinition => m !== null);

		const renamedIds = new Map<string, string>();
		for (const raw of rawModels) {
			const rec = raw as Record<string, unknown>;
			const prevModelId =
				typeof rec.previousModelId === "string" && rec.previousModelId.trim()
					? rec.previousModelId.trim()
					: typeof params.previousModelId === "string" && params.previousModelId.trim() && rawModels.length === 1
						? params.previousModelId.trim()
						: undefined;
			const targetId = typeof rec.id === "string" ? rec.id.trim() : "";
			const prevIdx = prevModelId ? nextModels.findIndex((m) => m.id === prevModelId) : -1;
			const curIdx = nextModels.findIndex((m) => m.id === targetId);
			const existingModel = curIdx >= 0 ? nextModels[curIdx] : prevIdx >= 0 ? nextModels[prevIdx] : undefined;
			const model = buildModelRecord(rec, providerApi, existingModel);

			if (prevModelId && prevIdx >= 0 && prevModelId !== model.id) {
				if (curIdx >= 0 && curIdx !== prevIdx) {
					nextModels[curIdx] = model;
					nextModels.splice(prevIdx, 1);
				} else {
					nextModels[prevIdx] = model;
				}
				renamedIds.set(prevModelId, model.id);
			} else if (curIdx >= 0) {
				nextModels[curIdx] = model;
			} else {
				nextModels.push(model);
			}
		}

		providersMap[providerId] = { ...existing, models: nextModels };
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		const settingsPath = resolveDesktopSettingsPath(agentDir);
		const settings = await readJsonRecordStrict(settingsPath, "settings.json");
		let settingsChanged = false;
		if (settings.defaultProvider === undefined || settings.defaultProvider === "") {
			settings.defaultProvider = providerId;
			settingsChanged = true;
		}
		if (
			settings.defaultProvider === providerId &&
			typeof settings.defaultModel === "string" &&
			renamedIds.has(settings.defaultModel)
		) {
			settings.defaultModel = renamedIds.get(settings.defaultModel);
			settingsChanged = true;
		}
		if ((settings.defaultModel === undefined || settings.defaultModel === "") && nextModels.length) {
			settings.defaultModel = nextModels[0].id;
			settingsChanged = true;
		}
		if (settingsChanged) await writeJsonAtomic(settingsPath, settings);

		const { storage: authStorage } = await openAuthStorageReadOnly(agentDir);
		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			provider: normalizeProvider(providerId, providersMap[providerId], authStorage),
			models: nextModels,
			catalogRefreshed,
		};
	});
}

export function deleteModel(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const agentDir = effectiveAgentDir(hooks?.agentDir);
		const providerId = validateProviderId(params.providerId);
		const modelId = typeof params.modelId === "string" ? params.modelId.trim() : "";
		if (!modelId) throw new BridgeError("invalid_params", "modelId is required");
		const modelsPath = resolveDesktopModelsPath(agentDir);
		const modelsDoc = await readJsonRecordStrict(modelsPath, "models.json");
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};
		const existing = isRecord(providersMap[providerId])
			? (providersMap[providerId] as Record<string, unknown>)
			: undefined;
		if (!existing) {
			throw new BridgeError("not_found", `Provider "${providerId}" not found in models.json`);
		}
		const nextModels = (Array.isArray(existing.models) ? existing.models : []).filter(
			(m) => !(isRecord(m) && m.id === modelId),
		);
		providersMap[providerId] = { ...existing, models: nextModels };
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		const settingsPath = resolveDesktopSettingsPath(agentDir);
		const settings = await readJsonRecordStrict(settingsPath, "settings.json");
		if (settings.defaultProvider === providerId && settings.defaultModel === modelId) {
			const fallback = normalizeProvider(providerId, providersMap[providerId]).models[0];
			if (fallback) settings.defaultModel = fallback.id;
			else delete settings.defaultModel;
			await writeJsonAtomic(settingsPath, settings);
		}
		const { storage: authStorage } = await openAuthStorageReadOnly(agentDir);
		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			deleted: modelId,
			provider: normalizeProvider(providerId, providersMap[providerId], authStorage),
			models: nextModels,
			catalogRefreshed,
		};
	});
}

function guessReasoning(id: string, raw: Record<string, unknown>): boolean {
	if (typeof raw.reasoning === "boolean") return raw.reasoning;
	if (isRecord(raw.capabilities) && typeof raw.capabilities.reasoning === "boolean") {
		return raw.capabilities.reasoning;
	}
	if (typeof raw.thinking === "boolean") return raw.thinking;
	if (
		Array.isArray(raw.supported_parameters) &&
		raw.supported_parameters.some((p) => p === "reasoning" || p === "include_reasoning")
	) {
		return true;
	}
	const s = id.toLowerCase();
	return (
		/(^|[^a-z0-9])(o1|o3|o4)([^a-z0-9]|$)/.test(s) ||
		/(^|[^a-z0-9])r1([^a-z0-9]|$)/.test(s) ||
		/reasoning|thinking|qwq|reasoner/.test(s)
	);
}

function guessInputModalities(raw: Record<string, unknown>): string[] {
	if (Array.isArray(raw.input)) {
		return normalizeInput(raw.input);
	}
	const hasVisionFlag =
		raw.vision === true ||
		raw.supports_vision === true ||
		raw.supportsVision === true ||
		(isRecord(raw.capabilities) && (raw.capabilities.vision === true || raw.capabilities.image === true));
	if (hasVisionFlag) return ["text", "image"];

	const checkModalityArray = (arr: unknown): boolean =>
		Array.isArray(arr) && arr.some((v) => typeof v === "string" && /image|vision/i.test(v));

	if (
		checkModalityArray(raw.modalities) ||
		checkModalityArray(raw.input_modalities) ||
		checkModalityArray(raw.inputModalities) ||
		(isRecord(raw.architecture) && checkModalityArray(raw.architecture.input_modalities))
	) {
		return ["text", "image"];
	}

	if (isRecord(raw.architecture) && typeof raw.architecture.modality === "string") {
		const inputSide = raw.architecture.modality.split("->")[0] ?? raw.architecture.modality;
		if (/image|vision/i.test(inputSide)) {
			return ["text", "image"];
		}
	}

	return ["text"];
}

function parseRemoteModelCost(raw: Record<string, unknown>): DesktopModelCost | undefined {
	if (isRecord(raw.cost)) {
		const input = asNonNegativeNumber(raw.cost.input);
		const output = asNonNegativeNumber(raw.cost.output);
		if (input !== undefined && output !== undefined) {
			return {
				input,
				output,
				cacheRead: asNonNegativeNumber(raw.cost.cacheRead) ?? 0,
				cacheWrite: asNonNegativeNumber(raw.cost.cacheWrite) ?? 0,
			};
		}
	}
	// OpenRouter returns pricing in $/token strings; convert to $/M tokens.
	if (isRecord(raw.pricing)) {
		const promptPerToken = asNonNegativeNumber(raw.pricing.prompt);
		const completionPerToken = asNonNegativeNumber(raw.pricing.completion);
		if (promptPerToken !== undefined && completionPerToken !== undefined) {
			const toPerMillion = (v: number) => Math.round(v * 1_000_000 * 1_000_000) / 1_000_000;
			const cacheRead = asNonNegativeNumber(raw.pricing.input_cache_read);
			const cacheWrite = asNonNegativeNumber(raw.pricing.input_cache_write);
			return {
				input: toPerMillion(promptPerToken),
				output: toPerMillion(completionPerToken),
				cacheRead: cacheRead !== undefined ? toPerMillion(cacheRead) : 0,
				cacheWrite: cacheWrite !== undefined ? toPerMillion(cacheWrite) : 0,
			};
		}
	}
	return undefined;
}

export function mapRemoteModel(raw: unknown): RemoteModelCandidate | null {
	if (!isRecord(raw)) return null;

	// Gemini models list returns supportedGenerationMethods; skip pure embedding/non-generative models when specified.
	if (Array.isArray(raw.supportedGenerationMethods) && raw.supportedGenerationMethods.length > 0) {
		const supportsGenerate = raw.supportedGenerationMethods.some(
			(m) => typeof m === "string" && /generateContent|bidiGenerateContent|streamGenerateContent/i.test(m),
		);
		if (!supportsGenerate) return null;
	}

	let id = typeof raw.id === "string" && raw.id.trim() ? raw.id.trim() : "";
	if (!id && typeof raw.name === "string" && raw.name.trim()) {
		id = raw.name.trim().replace(/^models\//, "");
	}
	if (!id) return null;

	const displayName =
		typeof raw.display_name === "string" && raw.display_name.trim()
			? raw.display_name.trim()
			: typeof raw.displayName === "string" && raw.displayName.trim()
				? raw.displayName.trim()
				: typeof raw.name === "string" && raw.name.trim() && !raw.name.trim().startsWith("models/")
					? raw.name.trim()
					: id;

	const topProvider = isRecord(raw.top_provider) ? raw.top_provider : undefined;
	const ctxRaw =
		raw.context_window ??
		raw.context_length ??
		raw.max_context_length ??
		raw.contextWindow ??
		raw.inputTokenLimit ??
		raw.input_token_limit ??
		topProvider?.context_length;
	const maxRaw =
		raw.max_tokens ??
		raw.maxTokens ??
		raw.max_output_tokens ??
		raw.maxOutputTokens ??
		raw.outputTokenLimit ??
		raw.output_token_limit ??
		topProvider?.max_completion_tokens;

	const cost = parseRemoteModelCost(raw);
	return {
		id,
		name: displayName,
		contextWindow: asPositiveInt(ctxRaw, 128_000),
		maxTokens: asPositiveInt(maxRaw, 8_192),
		reasoning: guessReasoning(id, raw),
		input: guessInputModalities(raw),
		...(cost ? { cost } : {}),
	};
}

function mergeHeadersCaseInsensitive(
	base: Record<string, string>,
	overrides?: Record<string, string>,
): Record<string, string> {
	const out: Record<string, string> = { ...base };
	if (!overrides) return out;
	for (const [k, v] of Object.entries(overrides)) {
		const lower = k.toLowerCase();
		for (const existing of Object.keys(out)) {
			if (existing.toLowerCase() === lower && existing !== k) {
				delete out[existing];
			}
		}
		out[k] = v;
	}
	return out;
}

function hasHeaderCaseInsensitive(headers: Record<string, string> | undefined, name: string): boolean {
	if (!headers) return false;
	const lower = name.toLowerCase();
	return Object.keys(headers).some((k) => k.toLowerCase() === lower);
}

function resolveProviderHeaders(rawHeaders: Record<string, string> | undefined): {
	headers?: Record<string, string>;
	error?: string;
} {
	if (!rawHeaders) return {};
	const resolved: Record<string, string> = {};
	for (const [key, rawVal] of Object.entries(rawHeaders)) {
		const trimmed = rawVal.trim();
		if (trimmed.startsWith("!")) {
			const val = resolveConfigValueUncached(trimmed);
			if (!val) {
				return { error: `Failed to resolve custom header "${key}" from shell command: ${trimmed.slice(1)}` };
			}
			resolved[key] = val;
		} else if (process.env[trimmed] !== undefined) {
			const envVal = process.env[trimmed];
			if (!envVal) {
				return { error: `Custom header "${key}" references empty environment variable "${trimmed}".` };
			}
			resolved[key] = envVal;
		} else if (looksLikeEnvVarName(trimmed)) {
			return { error: `Custom header "${key}" references unset environment variable "${trimmed}".` };
		} else {
			resolved[key] = rawVal;
		}
	}
	return { headers: Object.keys(resolved).length > 0 ? resolved : undefined };
}

function isOfficialAnthropicHost(baseUrl: string): boolean {
	try {
		return new URL(baseUrl).hostname.toLowerCase() === "api.anthropic.com";
	} catch {
		return false;
	}
}

function buildModelsEndpoints(api: string, cleanBase: string): string[] {
	if (cleanBase.endsWith("/models")) {
		return [cleanBase];
	}
	if (api === "anthropic-messages") {
		if (cleanBase.endsWith("/v1")) {
			return [`${cleanBase}/models`];
		}
		return [`${cleanBase}/v1/models`, `${cleanBase}/models`];
	}
	if (api === "google-generative-ai") {
		if (/\/v1(beta)?$/.test(cleanBase)) {
			return [`${cleanBase}/models`];
		}
		return [`${cleanBase}/models`, `${cleanBase}/v1beta/models`];
	}
	if (cleanBase.endsWith("/v1")) {
		return [`${cleanBase}/models`];
	}
	return [`${cleanBase}/models`, `${cleanBase}/v1/models`];
}

function buildRequestHeaders(
	api: string,
	apiKey: string | undefined,
	authHeader: boolean | undefined,
	customHeaders: Record<string, string> | undefined,
	forceBearerForAnthropicProxy = false,
): Record<string, string> {
	const base: Record<string, string> = { "content-type": "application/json" };
	if (api === "anthropic-messages") {
		base["anthropic-version"] = "2023-06-01";
		if (apiKey) {
			if (authHeader === true || forceBearerForAnthropicProxy) {
				base.Authorization = `Bearer ${apiKey}`;
			} else if (authHeader !== false) {
				base["x-api-key"] = apiKey;
			}
		}
	} else if (api === "google-generative-ai") {
		if (apiKey) {
			if (authHeader === true) {
				base.Authorization = `Bearer ${apiKey}`;
			} else if (authHeader !== false) {
				base["x-goog-api-key"] = apiKey;
			}
		}
	} else {
		if (apiKey && authHeader !== false) {
			base.Authorization = `Bearer ${apiKey}`;
		}
	}
	return mergeHeadersCaseInsensitive(base, customHeaders);
}

function extractHttpErrorDetail(text: string): string {
	let detail = text.slice(0, 300);
	try {
		const parsed: unknown = JSON.parse(text);
		if (isRecord(parsed)) {
			if (isRecord(parsed.error) && typeof parsed.error.message === "string") {
				detail = parsed.error.message;
			} else if (typeof parsed.error === "string") {
				detail = parsed.error;
			} else if (typeof parsed.message === "string") {
				detail = parsed.message;
			}
		}
	} catch {
		/* non-json body */
	}
	return detail;
}

interface ProviderRemoteExecutionResult {
	ok: boolean;
	status: number;
	url: string;
	authSource: string;
	latencyMs: number;
	models: RemoteModelCandidate[];
	rawBody?: unknown;
	error?: string;
}

async function executeProviderModelsQuery(
	params: Record<string, unknown>,
	fetchImpl?: FetchLike,
	options?: SettingsStoreOptions,
	allowNonListJsonForTest = false,
): Promise<ProviderRemoteExecutionResult> {
	const startedAt = Date.now();
	const agentDir = effectiveAgentDir(options?.agentDir);
	const providerIdParam = typeof params.providerId === "string" ? params.providerId.trim() : "";
	let storedProvider: Record<string, unknown> = {};
	if (providerIdParam) {
		const map = await readProvidersMap(agentDir);
		if (isRecord(map[providerIdParam])) storedProvider = map[providerIdParam] as Record<string, unknown>;
	}

	const baseUrlRaw =
		typeof params.baseUrl === "string" && params.baseUrl.trim()
			? params.baseUrl.trim()
			: typeof storedProvider.baseUrl === "string"
				? storedProvider.baseUrl.trim()
				: "";
	if (!baseUrlRaw) {
		return {
			ok: false,
			status: 0,
			url: "",
			authSource: "none",
			latencyMs: Date.now() - startedAt,
			models: [],
			error: "baseUrl is required to query provider endpoint",
		};
	}

	const cleanBase = baseUrlRaw.replace(/\/+$/, "");
	const api =
		typeof params.api === "string" && params.api.trim()
			? params.api.trim()
			: typeof storedProvider.api === "string" && storedProvider.api
				? storedProvider.api
				: "openai-completions";
	const endpoints = buildModelsEndpoints(api, cleanBase);
	const primaryUrl = endpoints[0];

	const authHeader =
		typeof params.authHeader === "boolean"
			? params.authHeader
			: params.authHeader === null
				? undefined
				: typeof storedProvider.authHeader === "boolean"
					? storedProvider.authHeader
					: undefined;

	const storedHeaders = normalizeHeadersRecord(storedProvider.headers);
	const paramHeaders =
		params.headers === null
			? undefined
			: isRecord(params.headers)
				? normalizeHeadersRecord(params.headers)
				: undefined;
	const mergedRawHeaders =
		params.headers === null
			? undefined
			: storedHeaders || paramHeaders
				? mergeHeadersCaseInsensitive(storedHeaders ?? {}, paramHeaders)
				: undefined;
	const resolvedHeaders = resolveProviderHeaders(mergedRawHeaders);
	if (resolvedHeaders.error) {
		return {
			ok: false,
			status: 0,
			url: primaryUrl,
			authSource: "none",
			latencyMs: Date.now() - startedAt,
			models: [],
			error: resolvedHeaders.error,
		};
	}

	const apiKeyParam = params.apiKey !== undefined && params.apiKey !== null ? String(params.apiKey) : undefined;
	const storedApiKey = typeof storedProvider.apiKey === "string" ? storedProvider.apiKey : undefined;
	const credential = await resolveProviderCredential({
		providerId: providerIdParam || undefined,
		apiKeyInput: apiKeyParam,
		storedApiKey,
		agentDir,
	});
	if (credential.error) {
		return {
			ok: false,
			status: 0,
			url: primaryUrl,
			authSource: credential.authSource,
			latencyMs: Date.now() - startedAt,
			models: [],
			error: credential.error,
		};
	}

	const doFetch: FetchLike = fetchImpl ?? ((u, init) => fetch(u, init as RequestInit));
	const controller = new AbortController();
	const timer = setTimeout(() => controller.abort(), 12_000);
	if (typeof timer.unref === "function") timer.unref();

	let lastUrl = primaryUrl;
	try {
		let res: Awaited<ReturnType<FetchLike>> | undefined;
		let text = "";

		for (let i = 0; i < endpoints.length; i++) {
			const url = endpoints[i];
			lastUrl = url;
			const headers = buildRequestHeaders(api, credential.apiKey, authHeader, resolvedHeaders.headers, false);
			res = await doFetch(url, {
				method: "GET",
				headers,
				signal: controller.signal,
			});
			text = await res.text();

			// Many custom non-official Anthropic proxies expect Authorization: Bearer instead of x-api-key.
			if (
				!res.ok &&
				(res.status === 401 || res.status === 403) &&
				api === "anthropic-messages" &&
				credential.apiKey &&
				authHeader === undefined &&
				!isOfficialAnthropicHost(cleanBase) &&
				!hasHeaderCaseInsensitive(resolvedHeaders.headers, "authorization")
			) {
				const bearerHeaders = buildRequestHeaders(
					api,
					credential.apiKey,
					authHeader,
					resolvedHeaders.headers,
					true,
				);
				const retryRes = await doFetch(url, {
					method: "GET",
					headers: bearerHeaders,
					signal: controller.signal,
				});
				const retryText = await retryRes.text();
				if (retryRes.ok) {
					res = retryRes;
					text = retryText;
					break;
				}
			}

			if (res.ok || res.status !== 404 || i === endpoints.length - 1) {
				break;
			}
		}

		if (!res) {
			return {
				ok: false,
				status: 0,
				url: lastUrl,
				authSource: credential.authSource,
				latencyMs: Date.now() - startedAt,
				models: [],
				error: `No endpoint available for ${cleanBase}`,
			};
		}

		if (!res.ok) {
			const detail = extractHttpErrorDetail(text);
			const msg = `HTTP ${res.status}${res.statusText ? ` ${res.statusText}` : ""} (using ${credential.authSource})${detail ? `: ${detail}` : ""}`;
			return {
				ok: false,
				status: res.status,
				url: lastUrl,
				authSource: credential.authSource,
				latencyMs: Date.now() - startedAt,
				models: [],
				error: msg,
			};
		}

		let body: unknown;
		try {
			body = JSON.parse(text);
		} catch {
			if (allowNonListJsonForTest) {
				return {
					ok: true,
					status: res.status,
					url: lastUrl,
					authSource: credential.authSource,
					latencyMs: Date.now() - startedAt,
					models: [],
				};
			}
			return {
				ok: false,
				status: res.status,
				url: lastUrl,
				authSource: credential.authSource,
				latencyMs: Date.now() - startedAt,
				models: [],
				error: `Invalid JSON from ${lastUrl}`,
			};
		}

		const list: unknown[] = Array.isArray(body)
			? body
			: isRecord(body) && Array.isArray(body.data)
				? body.data
				: isRecord(body) && Array.isArray(body.models)
					? body.models
					: [];

		const seen = new Set<string>();
		const models: RemoteModelCandidate[] = [];
		for (const rawItem of list) {
			const mapped = mapRemoteModel(rawItem);
			if (!mapped || seen.has(mapped.id)) continue;
			seen.add(mapped.id);
			models.push(mapped);
		}

		return {
			ok: true,
			status: res.status,
			url: lastUrl,
			authSource: credential.authSource,
			latencyMs: Date.now() - startedAt,
			models,
			rawBody: body,
		};
	} catch (err) {
		const isAbort = err instanceof Error && (err.name === "AbortError" || /aborted/i.test(err.message));
		const msg = isAbort
			? `Request to ${lastUrl} timed out after 12s (using ${credential.authSource})`
			: `Failed to fetch ${lastUrl} (using ${credential.authSource}): ${err instanceof Error ? err.message : String(err)}`;
		return {
			ok: false,
			status: 0,
			url: lastUrl,
			authSource: credential.authSource,
			latencyMs: Date.now() - startedAt,
			models: [],
			error: msg,
		};
	} finally {
		clearTimeout(timer);
	}
}

export async function fetchRemoteModels(
	params: Record<string, unknown>,
	fetchImpl?: FetchLike,
	options?: SettingsStoreOptions,
): Promise<Record<string, unknown>> {
	const result = await executeProviderModelsQuery(params, fetchImpl, options, false);
	if (!result.ok) {
		return {
			ok: false,
			status: result.status,
			url: result.url,
			authSource: result.authSource,
			error: result.error,
			models: [],
		};
	}
	return {
		ok: true,
		status: result.status,
		url: result.url,
		authSource: result.authSource,
		count: result.models.length,
		models: result.models,
	};
}

export async function testProviderConnection(
	params: Record<string, unknown>,
	fetchImpl?: FetchLike,
	options?: SettingsStoreOptions,
): Promise<Record<string, unknown>> {
	const result = await executeProviderModelsQuery(params, fetchImpl, options, true);
	if (!result.ok) {
		return {
			ok: false,
			status: result.status,
			latencyMs: result.latencyMs,
			url: result.url,
			authSource: result.authSource,
			error: result.error,
		};
	}
	return {
		ok: true,
		status: result.status,
		latencyMs: result.latencyMs,
		url: result.url,
		authSource: result.authSource,
		modelCount: result.models.length,
	};
}

export async function readDesktopSettingsFromDisk(options?: SettingsStoreOptions): Promise<Record<string, unknown>> {
	return readSettingsRecord(options?.agentDir);
}

export async function readDesktopModelsFromDisk(options?: SettingsStoreOptions): Promise<Record<string, unknown>> {
	return readJsonRecord(resolveDesktopModelsPath(options?.agentDir));
}
