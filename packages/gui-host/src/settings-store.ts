import { promises as fsp } from "node:fs";
import { dirname, join } from "node:path";
import { BridgeError, isRecord } from "./protocol.js";
import { resolveDesktopAgentDir } from "./desktop-paths.js";

export interface DesktopModelDefinition {
	id: string;
	name: string;
	contextWindow: number;
	maxTokens: number;
	reasoning: boolean;
	input: string[];
	api?: string;
	[key: string]: unknown;
}

export interface DesktopProviderInfo {
	id: string;
	providerId: string;
	name: string;
	baseUrl: string;
	apiKey: string;
	api: string;
	models: DesktopModelDefinition[];
}

export interface RemoteModelCandidate {
	id: string;
	name: string;
	contextWindow: number;
	maxTokens: number;
	reasoning: boolean;
}

export type FetchLike = (url: string, init?: Record<string, unknown>) => Promise<{
	ok: boolean;
	status: number;
	statusText?: string;
	text(): Promise<string>;
}>;

export interface SettingsStoreHooks {
	refreshCatalog?: () => Promise<void>;
}

const FORBIDDEN_OBJECT_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const TRANSIENT_RENAME_CODES = new Set(["EPERM", "EBUSY", "EACCES"]);

let writeChain: Promise<unknown> = Promise.resolve();

export function withSettingsWriteLock<T>(fn: () => Promise<T>): Promise<T> {
	const run = writeChain.then(fn, fn);
	writeChain = run.then(() => undefined, () => undefined);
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

export function resolveDesktopSettingsPath(): string {
	return join(resolveDesktopAgentDir(), "settings.json");
}

export function resolveDesktopModelsPath(): string {
	return join(resolveDesktopAgentDir(), "models.json");
}

export async function readJsonRecord(filePath: string): Promise<Record<string, unknown>> {
	try {
		const raw = await fsp.readFile(filePath, "utf8");
		const parsed: unknown = JSON.parse(raw);
		return isRecord(parsed) ? parsed : {};
	} catch (err) {
		if ((err as NodeJS.ErrnoException)?.code === "ENOENT") return {};
		process.stderr.write(`[gui-host] failed to read JSON ${filePath}: ${err instanceof Error ? err.message : String(err)}\n`);
		return {};
	}
}

export async function writeJsonAtomic(
	filePath: string,
	value: unknown,
	options?: { mode?: number },
): Promise<void> {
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

function asPositiveInt(value: unknown, fallback: number): number {
	const n = typeof value === "number" ? value : typeof value === "string" && value.trim() ? Number(value) : NaN;
	if (!Number.isFinite(n) || n <= 0) return fallback;
	return Math.floor(n);
}

function normalizeInput(value: unknown): string[] {
	if (Array.isArray(value)) {
		const items = value.filter((v): v is string => v === "text" || v === "image");
		if (items.length) return [...new Set(items)];
	}
	return ["text"];
}

function normalizeModel(raw: unknown, fallbackApi?: string): DesktopModelDefinition | null {
	if (!isRecord(raw) || typeof raw.id !== "string" || !raw.id.trim()) return null;
	const id = raw.id.trim();
	return {
		...raw,
		id,
		name: typeof raw.name === "string" && raw.name.trim() ? raw.name.trim() : id,
		...(typeof raw.api === "string" && raw.api.trim() ? { api: raw.api.trim() } : fallbackApi ? { api: fallbackApi } : {}),
		reasoning: typeof raw.reasoning === "boolean" ? raw.reasoning : false,
		input: normalizeInput(raw.input),
		contextWindow: asPositiveInt(raw.contextWindow, 128_000),
		maxTokens: asPositiveInt(raw.maxTokens, 8_192),
	};
}

function normalizeProvider(id: string, raw: unknown): DesktopProviderInfo {
	const obj = isRecord(raw) ? raw : {};
	const modelsRaw = Array.isArray(obj.models) ? obj.models : [];
	const api = typeof obj.api === "string" && obj.api.trim() ? obj.api.trim() : "openai-completions";
	const models = modelsRaw
		.map((m) => normalizeModel(m, api))
		.filter((m): m is DesktopModelDefinition => m !== null);
	return {
		id,
		providerId: id,
		name: typeof obj.name === "string" && obj.name.trim() ? obj.name.trim() : id,
		baseUrl: typeof obj.baseUrl === "string" ? obj.baseUrl.trim() : "",
		apiKey: typeof obj.apiKey === "string" ? obj.apiKey : "",
		api,
		models,
	};
}

async function readProvidersMap(): Promise<Record<string, unknown>> {
	const data = await readJsonRecord(resolveDesktopModelsPath());
	return isRecord(data.providers) ? { ...data.providers } : {};
}

async function readSettingsRecord(): Promise<Record<string, unknown>> {
	return readJsonRecord(resolveDesktopSettingsPath());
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

export async function listProviders(): Promise<{
	providers: DesktopProviderInfo[];
	defaultProvider: string;
	defaultModel: string;
	modelsPath: string;
	settingsPath: string;
	agentDir: string;
}> {
	const map = await readProvidersMap();
	const settings = await readSettingsRecord();
	const providers = Object.entries(map).map(([id, raw]) => normalizeProvider(id, raw));
	return {
		providers,
		defaultProvider: typeof settings.defaultProvider === "string" ? settings.defaultProvider : "",
		defaultModel: typeof settings.defaultModel === "string" ? settings.defaultModel : "",
		modelsPath: resolveDesktopModelsPath(),
		settingsPath: resolveDesktopSettingsPath(),
		agentDir: resolveDesktopAgentDir(),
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

export function upsertProvider(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const providerId = validateProviderId(params.providerId ?? params.id);
		const modelsPath = resolveDesktopModelsPath();
		const settingsPath = resolveDesktopSettingsPath();
		const modelsDoc = await readJsonRecord(modelsPath);
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};
		const prev = isRecord(providersMap[providerId]) ? providersMap[providerId] as Record<string, unknown> : {};
		const prevModels = Array.isArray(prev.models) ? prev.models : [];

		const name = typeof params.name === "string" && params.name.trim() ? params.name.trim() : (typeof prev.name === "string" && prev.name.trim() ? prev.name : providerId);
		const baseUrlRaw = params.baseUrl !== undefined ? params.baseUrl : prev.baseUrl;
		const baseUrl = typeof baseUrlRaw === "string" ? baseUrlRaw.trim().replace(/\/+$/, "") : "";
		const apiKey = params.apiKey !== undefined ? String(params.apiKey ?? "") : (typeof prev.apiKey === "string" ? prev.apiKey : "");
		const api = typeof params.api === "string" && params.api.trim()
			? params.api.trim()
			: (typeof prev.api === "string" && prev.api.trim() ? prev.api : "openai-completions");

		const models = params.models !== undefined && Array.isArray(params.models)
			? params.models.map((m) => normalizeModel(m, api)).filter((m): m is DesktopModelDefinition => m !== null)
			: prevModels;

		providersMap[providerId] = {
			...prev,
			name,
			...(baseUrl ? { baseUrl } : {}),
			...(apiKey ? { apiKey } : {}),
			api,
			models,
		};
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		const settings = await readSettingsRecord();
		let settingsChanged = false;
		const allIds = Object.keys(providersMap);
		const curDefaultProvider = typeof settings.defaultProvider === "string" ? settings.defaultProvider : "";
		const shouldAdopt = !curDefaultProvider || !providersMap[curDefaultProvider] || params.setDefault === true;
		let nextDefaultProvider = curDefaultProvider;
		if (shouldAdopt && allIds.includes(providerId)) {
			nextDefaultProvider = providerId;
			settings.defaultProvider = providerId;
			settingsChanged = true;
		}
		const curDefaultModel = typeof settings.defaultModel === "string" ? settings.defaultModel : "";
		const activeProviderModels = normalizeProvider(nextDefaultProvider || providerId, providersMap[nextDefaultProvider || providerId]).models;
		if (!curDefaultModel && activeProviderModels.length > 0) {
			settings.defaultModel = activeProviderModels[0].id;
			settingsChanged = true;
		}
		if (settingsChanged || !Object.keys(settings).length) {
			await writeJsonAtomic(settingsPath, settings);
		}

		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			provider: normalizeProvider(providerId, providersMap[providerId]),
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
		const providerId = validateProviderId(params.providerId ?? params.id);
		const modelsPath = resolveDesktopModelsPath();
		const settingsPath = resolveDesktopSettingsPath();
		const modelsDoc = await readJsonRecord(modelsPath);
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};
		delete providersMap[providerId];
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		const settings = await readSettingsRecord();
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

function buildModelRecord(raw: Record<string, unknown>, providerApi: string): DesktopModelDefinition {
	const id = typeof raw.id === "string" ? raw.id.trim() : "";
	if (!id) throw new BridgeError("invalid_params", "model.id is required");
	return {
		...raw,
		id,
		name: typeof raw.name === "string" && raw.name.trim() ? raw.name.trim() : id,
		api: typeof raw.api === "string" && raw.api.trim() ? raw.api.trim() : providerApi,
		contextWindow: asPositiveInt(raw.contextWindow, 128_000),
		maxTokens: asPositiveInt(raw.maxTokens, 8_192),
		reasoning: typeof raw.reasoning === "boolean" ? raw.reasoning : false,
		input: normalizeInput(raw.input),
	};
}

export function upsertModels(
	params: Record<string, unknown>,
	hooks?: SettingsStoreHooks,
): Promise<Record<string, unknown>> {
	return withWriteLock(async () => {
		const providerId = validateProviderId(params.providerId);
		const rawModels: unknown[] = Array.isArray(params.models)
			? params.models
			: isRecord(params.model) ? [params.model] : [];
		if (!rawModels.length || rawModels.some((m) => !isRecord(m))) {
			throw new BridgeError("invalid_params", "model object or non-empty models array is required");
		}
		const modelsPath = resolveDesktopModelsPath();
		const modelsDoc = await readJsonRecord(modelsPath);
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};
		const existing = isRecord(providersMap[providerId]) ? providersMap[providerId] as Record<string, unknown> : undefined;
		if (!existing) {
			throw new BridgeError("not_found", `Provider "${providerId}" not found in models.json. Save the provider first.`);
		}
		const providerApi = typeof existing.api === "string" && existing.api ? existing.api : "openai-completions";
		const nextModels = (Array.isArray(existing.models) ? existing.models : [])
			.map((m) => normalizeModel(m, providerApi))
			.filter((m): m is DesktopModelDefinition => m !== null);

		for (const raw of rawModels) {
			const rec = raw as Record<string, unknown>;
			const model = buildModelRecord(rec, providerApi);
			const idx = nextModels.findIndex((m) => m.id === model.id);
			if (idx >= 0) {
				nextModels[idx] = { ...nextModels[idx], ...model, input: model.input, reasoning: model.reasoning };
			} else {
				nextModels.push(model);
			}
		}
		providersMap[providerId] = { ...existing, models: nextModels };
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		const settings = await readSettingsRecord();
		let settingsChanged = false;
		if (settings.defaultProvider === undefined || settings.defaultProvider === "") {
			settings.defaultProvider = providerId;
			settingsChanged = true;
		}
		if ((settings.defaultModel === undefined || settings.defaultModel === "") && nextModels.length) {
			settings.defaultModel = nextModels[0].id;
			settingsChanged = true;
		}
		if (settingsChanged) await writeJsonAtomic(resolveDesktopSettingsPath(), settings);

		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			provider: normalizeProvider(providerId, providersMap[providerId]),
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
		const providerId = validateProviderId(params.providerId);
		const modelId = typeof params.modelId === "string" ? params.modelId.trim() : "";
		if (!modelId) throw new BridgeError("invalid_params", "modelId is required");
		const modelsPath = resolveDesktopModelsPath();
		const modelsDoc = await readJsonRecord(modelsPath);
		const providersMap = isRecord(modelsDoc.providers) ? { ...modelsDoc.providers } : {};
		const existing = isRecord(providersMap[providerId]) ? providersMap[providerId] as Record<string, unknown> : undefined;
		if (!existing) {
			throw new BridgeError("not_found", `Provider "${providerId}" not found in models.json`);
		}
		const nextModels = (Array.isArray(existing.models) ? existing.models : []).filter(
			(m) => !(isRecord(m) && m.id === modelId),
		);
		providersMap[providerId] = { ...existing, models: nextModels };
		await writeJsonAtomic(modelsPath, { ...modelsDoc, providers: providersMap });

		const settingsPath = resolveDesktopSettingsPath();
		const settings = await readSettingsRecord();
		if (settings.defaultProvider === providerId && settings.defaultModel === modelId) {
			const fallback = normalizeProvider(providerId, providersMap[providerId]).models[0];
			if (fallback) settings.defaultModel = fallback.id;
			else delete settings.defaultModel;
			await writeJsonAtomic(settingsPath, settings);
		}
		const catalogRefreshed = await notifyCatalogRefresh(hooks);
		return {
			saved: true,
			deleted: modelId,
			provider: normalizeProvider(providerId, providersMap[providerId]),
			models: nextModels,
			catalogRefreshed,
		};
	});
}

function guessReasoning(id: string, raw: Record<string, unknown>): boolean {
	if (typeof raw.reasoning === "boolean") return raw.reasoning;
	const s = id.toLowerCase();
	return /(^|[^a-z0-9])(o1|o3|o4)([^a-z0-9]|$)/.test(s)
		|| /(^|[^a-z0-9])r1([^a-z0-9]|$)/.test(s)
		|| /reasoning|thinking|qwq/.test(s);
}

export function mapRemoteModel(raw: unknown): RemoteModelCandidate | null {
	if (!isRecord(raw)) return null;
	const id = typeof raw.id === "string" && raw.id.trim() ? raw.id.trim() : "";
	if (!id) return null;
	const displayName = typeof raw.display_name === "string" && raw.display_name.trim()
		? raw.display_name.trim()
		: typeof raw.displayName === "string" && raw.displayName.trim()
			? raw.displayName.trim()
			: typeof raw.name === "string" && raw.name.trim() ? raw.name.trim() : id;
	const ctxRaw = raw.context_window ?? raw.context_length ?? raw.max_context_length ?? raw.contextWindow;
	const maxRaw = raw.max_tokens ?? raw.maxTokens ?? raw.max_output_tokens ?? raw.maxOutputTokens;
	return {
		id,
		name: displayName,
		contextWindow: asPositiveInt(ctxRaw, 128_000),
		maxTokens: asPositiveInt(maxRaw, 8_192),
		reasoning: guessReasoning(id, raw),
	};
}

export async function fetchRemoteModels(
	params: Record<string, unknown>,
	fetchImpl?: FetchLike,
): Promise<Record<string, unknown>> {
	const providerIdParam = typeof params.providerId === "string" ? params.providerId.trim() : "";
	let storedProvider: Record<string, unknown> = {};
	if (providerIdParam) {
		const map = await readProvidersMap();
		if (isRecord(map[providerIdParam])) storedProvider = map[providerIdParam] as Record<string, unknown>;
	}

	const baseUrlRaw = typeof params.baseUrl === "string" && params.baseUrl.trim()
		? params.baseUrl.trim()
		: typeof storedProvider.baseUrl === "string" ? storedProvider.baseUrl.trim() : "";
	if (!baseUrlRaw) {
		return { ok: false, status: 0, error: "baseUrl is required to fetch remote models", models: [] };
	}
	const cleanBase = baseUrlRaw.replace(/\/+$/, "");
	const url = cleanBase.endsWith("/models") ? cleanBase : `${cleanBase}/models`;
	const apiKey = params.apiKey !== undefined && params.apiKey !== null && String(params.apiKey).trim()
		? String(params.apiKey).trim()
		: typeof storedProvider.apiKey === "string" ? storedProvider.apiKey : "";
	const api = typeof params.api === "string" && params.api.trim()
		? params.api.trim()
		: typeof storedProvider.api === "string" && storedProvider.api ? storedProvider.api : "openai-completions";

	const headers: Record<string, string> = { "content-type": "application/json" };
	if (api === "anthropic-messages") {
		if (apiKey) headers["x-api-key"] = apiKey;
		headers["anthropic-version"] = "2023-06-01";
	} else if (apiKey) {
		headers.Authorization = `Bearer ${apiKey}`;
	}

	const doFetch: FetchLike = fetchImpl ?? ((u, init) => fetch(u, init as RequestInit));
	const controller = new AbortController();
	const timer = setTimeout(() => controller.abort(), 12_000);
	if (typeof timer.unref === "function") timer.unref();
	try {
		const res = await doFetch(url, {
			method: "GET",
			headers,
			signal: controller.signal,
		});
		const text = await res.text();
		if (!res.ok) {
			let detail = text.slice(0, 300);
			try {
				const parsed: unknown = JSON.parse(text);
				if (isRecord(parsed)) {
					const errObj = isRecord(parsed.error) ? parsed.error : parsed;
					if (typeof errObj.message === "string") detail = errObj.message;
				}
			} catch { /* non-json body */ }
			const msg = `HTTP ${res.status}${res.statusText ? ` ${res.statusText}` : ""}${detail ? `: ${detail}` : ""}`;
			return { ok: false, status: res.status, error: msg, models: [] };
		}
		let body: unknown;
		try {
			body = JSON.parse(text);
		} catch {
			return { ok: false, status: res.status, error: `Invalid JSON from ${url}`, models: [] };
		}
		const list: unknown[] = Array.isArray(body)
			? body
			: isRecord(body) && Array.isArray(body.data)
				? body.data
				: isRecord(body) && Array.isArray(body.models)
					? body.models
					: [];
		const models = list.map(mapRemoteModel).filter((m): m is RemoteModelCandidate => m !== null);
		return { ok: true, status: res.status, url, count: models.length, models };
	} catch (err) {
		const isAbort = err instanceof Error && (err.name === "AbortError" || /aborted/i.test(err.message));
		const msg = isAbort
			? `Request to ${url} timed out after 12s`
			: `Failed to fetch ${url}: ${err instanceof Error ? err.message : String(err)}`;
		return { ok: false, status: 0, error: msg, models: [] };
	} finally {
		clearTimeout(timer);
	}
}

export async function readDesktopSettingsFromDisk(): Promise<Record<string, unknown>> {
	return readSettingsRecord();
}

export async function readDesktopModelsFromDisk(): Promise<Record<string, unknown>> {
	return readJsonRecord(resolveDesktopModelsPath());
}
