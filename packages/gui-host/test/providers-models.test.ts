import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

process.env.PA_DAEMON_SOCKET =
	process.platform === "win32"
		? "\\\\.\\pipe\\pa-gui-host-providers-models-test"
		: join(tmpdir(), "pa-gui-host-providers-models-test.sock");
delete process.env.PA_DESKTOP_AGENT_DIR;

const { DaemonBridge } = await import("../src/daemon-bridge.ts");
const {
	clearProviderAuth,
	deleteModel,
	deleteProvider,
	fetchRemoteModels,
	listProviders,
	mapRemoteModel,
	setProviderAuth,
	testProviderConnection,
	upsertModels,
	upsertProvider,
} = await import("../src/settings-store.ts");

async function makeTempDir() {
	const dir = await mkdtemp(join(tmpdir(), "pa-providers-polish-"));
	return {
		dir,
		async cleanup() {
			await rm(dir, { recursive: true, force: true });
		},
	};
}

function withEnv(overrides: Record<string, string | undefined>, fn: () => Promise<void> | void): Promise<void> {
	const prev = new Map<string, string | undefined>();
	for (const [k, v] of Object.entries(overrides)) {
		prev.set(k, process.env[k]);
		if (v === undefined) delete process.env[k];
		else process.env[k] = v;
	}
	return Promise.resolve()
		.then(fn)
		.finally(() => {
			for (const [k, v] of prev.entries()) {
				if (v === undefined) delete process.env[k];
				else process.env[k] = v;
			}
		});
}

test("kanglives real-world bug: auth.json key resolves even when models.json references unset KANGLIVES_API_KEY", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await withEnv({ KANGLIVES_API_KEY: undefined }, async () => {
			const models97 = Array.from({ length: 97 }, (_, i) => ({
				id: `model-${i + 1}`,
				name: `Model ${i + 1}`,
				contextWindow: 128_000,
				maxTokens: 8_192,
				reasoning: false,
				input: ["text"],
			}));
			await writeFile(
				join(dir, "models.json"),
				JSON.stringify(
					{
						providers: {
							kanglives: {
								api: "openai-completions",
								baseUrl: "https://gpt.kanglives.top/v1",
								apiKey: "KANGLIVES_API_KEY",
								models: models97,
							},
						},
					},
					null,
					2,
				),
				"utf8",
			);
			await writeFile(
				join(dir, "auth.json"),
				JSON.stringify({ kanglives: { type: "api_key", key: "sk-real-kanglives-secret" } }, null, 2),
				"utf8",
			);

			const listed = await listProviders({ agentDir: dir });
			assert.equal(listed.providers.length, 1);
			const kl = listed.providers[0];
			assert.equal(kl.id, "kanglives");
			assert.equal(kl.models.length, 97);
			assert.equal(kl.authStatus, "configured");
			assert.equal(kl.authSource, "auth.json (api_key)");
			assert.equal(kl.hasAuthJsonCredential, true);
			assert.equal(kl.authJsonShadowsModelsKey, false);
			assert.ok(!JSON.stringify(listed).includes("sk-real-kanglives-secret"), "never leak auth.json secret");

			let seenAuthHeader = "";
			let seenUrl = "";
			const fakeFetch = async (url: string, init: any) => {
				seenUrl = url;
				seenAuthHeader = init?.headers?.Authorization ?? "";
				return {
					ok: true,
					status: 200,
					text: async () =>
						JSON.stringify({
							data: [
								{ id: "gpt-5", context_length: 256_000 },
								{ id: "claude-sonnet-4-5", capabilities: { vision: true, reasoning: true } },
							],
						}),
				};
			};

			// UI form passes raw models.json apiKey ("KANGLIVES_API_KEY") unchanged
			const fetched: any = await fetchRemoteModels(
				{
					providerId: "kanglives",
					baseUrl: "https://gpt.kanglives.top/v1",
					apiKey: "KANGLIVES_API_KEY",
					api: "openai-completions",
				},
				fakeFetch,
				{ agentDir: dir },
			);
			assert.equal(fetched.ok, true);
			assert.equal(seenUrl, "https://gpt.kanglives.top/v1/models");
			assert.equal(seenAuthHeader, "Bearer sk-real-kanglives-secret");
			assert.equal(fetched.authSource, "auth.json (api_key)");
			assert.equal(fetched.count, 2);
			assert.deepEqual(fetched.models[1].input, ["text", "image"]);
			assert.equal(fetched.models[1].reasoning, true);

			const tested: any = await testProviderConnection(
				{
					providerId: "kanglives",
					baseUrl: "https://gpt.kanglives.top/v1",
					apiKey: "KANGLIVES_API_KEY",
					api: "openai-completions",
				},
				fakeFetch,
				{ agentDir: dir },
			);
			assert.equal(tested.ok, true);
			assert.equal(tested.status, 200);
			assert.equal(tested.authSource, "auth.json (api_key)");
			assert.equal(tested.modelCount, 2);
			assert.equal(typeof tested.latencyMs, "number");
		});
	} finally {
		await cleanup();
	}
});

test("env var and !command resolution work, passive list does not execute !command, and unset env fails fast", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await withEnv({ MY_LIVE_ENV_KEY: "sk-from-env-42", MISSING_ENV_KEY: undefined }, async () => {
			// 1. Env var resolution
			let authHeader = "";
			const envRes: any = await fetchRemoteModels(
				{ baseUrl: "https://api.example.com/v1", apiKey: "MY_LIVE_ENV_KEY" },
				async (_url, init: any) => {
					authHeader = init?.headers?.Authorization ?? "";
					return { ok: true, status: 200, text: async () => JSON.stringify({ data: [{ id: "m1" }] }) };
				},
				{ agentDir: dir },
			);
			assert.equal(envRes.ok, true);
			assert.equal(authHeader, "Bearer sk-from-env-42");
			assert.equal(envRes.authSource, "env: MY_LIVE_ENV_KEY");

			// 2. Shell !command resolution
			const cmdRes: any = await fetchRemoteModels(
				{ baseUrl: "https://api.example.com/v1", apiKey: `!node -e "console.log('sk-from-cmd-99')"` },
				async (_url, init: any) => {
					authHeader = init?.headers?.Authorization ?? "";
					return { ok: true, status: 200, text: async () => JSON.stringify({ data: [{ id: "m2" }] }) };
				},
				{ agentDir: dir },
			);
			assert.equal(cmdRes.ok, true);
			assert.equal(authHeader, "Bearer sk-from-cmd-99");
			assert.equal(cmdRes.authSource, "command");

			// 3. Failing !command fails fast without calling fetch
			let fetchCalls = 0;
			const badCmdRes: any = await fetchRemoteModels(
				{ baseUrl: "https://api.example.com/v1", apiKey: `!node -e "process.exit(1)"` },
				async () => {
					fetchCalls++;
					return { ok: true, status: 200, text: async () => "{}" };
				},
				{ agentDir: dir },
			);
			assert.equal(badCmdRes.ok, false);
			assert.equal(fetchCalls, 0);
			assert.ok(badCmdRes.error.includes("did not output an API key"));

			// 4. Unset ENV_VAR_NAME fails fast WITHOUT sending Authorization: Bearer MISSING_ENV_KEY
			const missingRes: any = await fetchRemoteModels(
				{ providerId: "my-prov", baseUrl: "https://api.example.com/v1", apiKey: "MISSING_ENV_KEY" },
				async () => {
					fetchCalls++;
					return { ok: false, status: 401, text: async () => "Unauthorized" };
				},
				{ agentDir: dir },
			);
			assert.equal(missingRes.ok, false);
			assert.equal(fetchCalls, 0);
			assert.equal(missingRes.authSource, "env: MISSING_ENV_KEY");
			assert.ok(missingRes.error.includes('Environment variable "MISSING_ENV_KEY" is not set'));
			assert.ok(missingRes.error.includes("auth.json"));

			// 5. Passive providers.list NEVER executes !command
			const markerFile = join(dir, "cmd-executed.marker");
			const markerScript = `require('fs').writeFileSync(${JSON.stringify(markerFile)}, 'ran')`;
			await upsertProvider(
				{
					providerId: "cmd-prov",
					baseUrl: "https://api.example.com/v1",
					apiKey: `!node -e "${markerScript.replace(/"/g, '\\"')}"`,
				},
				{ agentDir: dir },
			);
			const listed = await listProviders({ agentDir: dir });
			assert.equal(listed.providers[0].authStatus, "configured");
			assert.equal(listed.providers[0].authSource, "command");
			await assert.rejects(() => readFile(markerFile, "utf8"), /ENOENT/);
		});
	} finally {
		await cleanup();
	}
});

test("edited literal key overrides stored auth.json during unsaved fetch/test", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await writeFile(
			join(dir, "models.json"),
			JSON.stringify({
				providers: {
					p1: {
						api: "openai-completions",
						baseUrl: "https://api.example.com/v1",
						apiKey: "P1_API_KEY",
						models: [],
					},
				},
			}),
			"utf8",
		);
		await writeFile(join(dir, "auth.json"), JSON.stringify({ p1: { type: "api_key", key: "sk-old-auth" } }), "utf8");

		let sentAuth = "";
		const res: any = await testProviderConnection(
			{ providerId: "p1", baseUrl: "https://api.example.com/v1", apiKey: "sk-new-unsaved-draft" },
			async (_u, init: any) => {
				sentAuth = init?.headers?.Authorization ?? "";
				return { ok: true, status: 200, text: async () => JSON.stringify({ data: [] }) };
			},
			{ agentDir: dir },
		);
		assert.equal(res.ok, true);
		assert.equal(sentAuth, "Bearer sk-new-unsaved-draft");
		assert.equal(res.authSource, "literal");
	} finally {
		await cleanup();
	}
});

test("auth.json OAuth credential resolves via AuthStorage for fetchRemoteModels and listProviders", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await writeFile(
			join(dir, "models.json"),
			JSON.stringify({
				providers: {
					anthropic: { api: "anthropic-messages", baseUrl: "https://api.anthropic.com", models: [] },
				},
			}),
			"utf8",
		);
		await writeFile(
			join(dir, "auth.json"),
			JSON.stringify({
				anthropic: {
					type: "oauth",
					access: "oauth-live-access-token",
					refresh: "oauth-refresh",
					expires: Date.now() + 3_600_000,
				},
			}),
			"utf8",
		);

		const listed = await listProviders({ agentDir: dir });
		assert.equal(listed.providers[0].authStatus, "configured");
		assert.equal(listed.providers[0].authSource, "auth.json (oauth)");
		assert.equal(listed.providers[0].hasAuthJsonCredential, true);
		assert.equal(listed.providers[0].authJsonCredentialType, "oauth");

		let capturedHeaders: Record<string, string> = {};
		let capturedUrl = "";
		const res: any = await fetchRemoteModels(
			{ providerId: "anthropic", baseUrl: "https://api.anthropic.com", api: "anthropic-messages" },
			async (url, init: any) => {
				capturedUrl = url;
				capturedHeaders = init?.headers ?? {};
				return { ok: true, status: 200, text: async () => JSON.stringify({ data: [{ id: "claude-sonnet-4-5" }] }) };
			},
			{ agentDir: dir },
		);
		assert.equal(res.ok, true);
		assert.equal(capturedUrl, "https://api.anthropic.com/v1/models");
		assert.equal(capturedHeaders["x-api-key"], "oauth-live-access-token");
		assert.equal(capturedHeaders["anthropic-version"], "2023-06-01");
		assert.equal(res.authSource, "auth.json (oauth)");
	} finally {
		await cleanup();
	}
});

test("multi-API endpoint normalization, Anthropic proxy Bearer retry, Gemini parsing, OpenAI 404 fallback, custom headers & authHeader=false", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await withEnv({ CUSTOM_HDR_ENV: "hdr-secret-val" }, async () => {
			// 1. Anthropic custom proxy: retries once with Bearer when x-api-key gets 401
			const anthCalls: Array<{ url: string; headers: Record<string, string> }> = [];
			const anthRes: any = await fetchRemoteModels(
				{
					baseUrl: "https://anth-proxy.example.com",
					apiKey: "sk-proxy-key",
					api: "anthropic-messages",
					headers: { "X-Tenant": "CUSTOM_HDR_ENV" },
				},
				async (url, init: any) => {
					anthCalls.push({ url, headers: init?.headers ?? {} });
					if (init?.headers?.["x-api-key"]) {
						return { ok: false, status: 401, statusText: "Unauthorized", text: async () => "use bearer" };
					}
					return { ok: true, status: 200, text: async () => JSON.stringify({ data: [{ id: "claude-opus-4" }] }) };
				},
				{ agentDir: dir },
			);
			assert.equal(anthRes.ok, true);
			assert.equal(anthCalls.length, 2);
			assert.equal(anthCalls[0].url, "https://anth-proxy.example.com/v1/models");
			assert.equal(anthCalls[0].headers["x-api-key"], "sk-proxy-key");
			assert.equal(anthCalls[0].headers["X-Tenant"], "hdr-secret-val");
			assert.equal(anthCalls[1].headers.Authorization, "Bearer sk-proxy-key");
			assert.equal(anthCalls[1].headers["x-api-key"], undefined);

			// 2. Google Generative AI: x-goog-api-key, /v1beta/models 404 fallback, Gemini model schema parsing
			const gemUrls: string[] = [];
			let gemHeaders: Record<string, string> = {};
			const gemRes: any = await fetchRemoteModels(
				{
					baseUrl: "https://generativelanguage.googleapis.com",
					apiKey: "AIzaSyTestKey",
					api: "google-generative-ai",
				},
				async (url, init: any) => {
					gemUrls.push(url);
					gemHeaders = init?.headers ?? {};
					if (url.endsWith("/models") && !url.includes("/v1beta/")) {
						return { ok: false, status: 404, text: async () => "not found" };
					}
					return {
						ok: true,
						status: 200,
						text: async () =>
							JSON.stringify({
								models: [
									{
										name: "models/gemini-2.5-pro",
										displayName: "Gemini 2.5 Pro",
										inputTokenLimit: 1_048_576,
										outputTokenLimit: 65_536,
										supportedGenerationMethods: ["generateContent", "countTokens"],
									},
									{
										name: "models/text-embedding-004",
										displayName: "Embedding",
										inputTokenLimit: 2048,
										supportedGenerationMethods: ["embedContent"],
									},
								],
							}),
					};
				},
				{ agentDir: dir },
			);
			assert.equal(gemRes.ok, true);
			assert.deepEqual(gemUrls, [
				"https://generativelanguage.googleapis.com/models",
				"https://generativelanguage.googleapis.com/v1beta/models",
			]);
			assert.equal(gemHeaders["x-goog-api-key"], "AIzaSyTestKey");
			assert.equal(gemHeaders.Authorization, undefined);
			assert.equal(gemRes.models.length, 1);
			assert.equal(gemRes.models[0].id, "gemini-2.5-pro");
			assert.equal(gemRes.models[0].name, "Gemini 2.5 Pro");
			assert.equal(gemRes.models[0].contextWindow, 1_048_576);
			assert.equal(gemRes.models[0].maxTokens, 65_536);

			// 3. OpenAI 404 fallback (/models -> /v1/models) and authHeader: false
			const oaiUrls: string[] = [];
			let oaiHeaders: Record<string, string> = {};
			const oaiRes: any = await fetchRemoteModels(
				{
					baseUrl: "https://local-llm.example.com",
					apiKey: "sk-ignored",
					api: "openai-responses",
					authHeader: false,
					headers: { "X-Custom-Auth": "token-abc" },
				},
				async (url, init: any) => {
					oaiUrls.push(url);
					oaiHeaders = init?.headers ?? {};
					if (!url.endsWith("/v1/models")) {
						return { ok: false, status: 404, text: async () => "nope" };
					}
					return { ok: true, status: 200, text: async () => JSON.stringify({ data: [{ id: "gpt-5" }] }) };
				},
				{ agentDir: dir },
			);
			assert.equal(oaiRes.ok, true);
			assert.deepEqual(oaiUrls, ["https://local-llm.example.com/models", "https://local-llm.example.com/v1/models"]);
			assert.equal(oaiHeaders.Authorization, undefined);
			assert.equal(oaiHeaders["X-Custom-Auth"], "token-abc");
		});
	} finally {
		await cleanup();
	}
});

test("corrupt models.json is reported in listProviders and NEVER wiped on write paths", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		const brokenRaw = '{ "providers": { "broken": [ ';
		const modelsPath = join(dir, "models.json");
		await writeFile(modelsPath, brokenRaw, "utf8");

		const listed = await listProviders({ agentDir: dir });
		assert.ok(listed.configError?.includes("models.json"), "listProviders reports parse error");
		assert.equal(listed.providers.length, 0);

		await assert.rejects(
			() => upsertProvider({ providerId: "new-p", baseUrl: "https://x.test/v1" }, { agentDir: dir }),
			(err: any) => err?.code === "invalid_config",
		);
		await assert.rejects(
			() => deleteProvider({ providerId: "broken" }, { agentDir: dir }),
			(err: any) => err?.code === "invalid_config",
		);
		await assert.rejects(
			() => upsertModels({ providerId: "broken", model: { id: "m1" } }, { agentDir: dir }),
			(err: any) => err?.code === "invalid_config",
		);
		await assert.rejects(
			() => deleteModel({ providerId: "broken", modelId: "m1" }, { agentDir: dir }),
			(err: any) => err?.code === "invalid_config",
		);

		assert.equal(await readFile(modelsPath, "utf8"), brokenRaw, "corrupt file preserved untouched");
	} finally {
		await cleanup();
	}
});

test("clearing fields deletes them instead of retaining stale ...prev, and preserves compat/cost/modelOverrides", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		const modelsPath = join(dir, "models.json");
		await writeFile(
			modelsPath,
			JSON.stringify({
				providers: {
					rich: {
						name: "Rich",
						baseUrl: "https://rich.example.com/v1",
						apiKey: "sk-initial",
						api: "openai-completions",
						headers: { "X-Old": "1" },
						authHeader: true,
						compat: { supportsStore: false },
						modelOverrides: { m1: { name: "Override" } },
						models: [
							{
								id: "m1",
								name: "Model 1",
								contextWindow: 128_000,
								maxTokens: 8_192,
								reasoning: false,
								input: ["text", "image"],
								cost: { input: 2.5, output: 10, cacheRead: 0.25, cacheWrite: 0 },
							},
						],
					},
				},
			}),
			"utf8",
		);

		await upsertProvider(
			{
				providerId: "rich",
				baseUrl: "",
				apiKey: "",
				headers: null,
				authHeader: null,
			},
			{ agentDir: dir },
		);

		const onDisk = JSON.parse(await readFile(modelsPath, "utf8"));
		assert.equal(onDisk.providers.rich.baseUrl, undefined);
		assert.equal(onDisk.providers.rich.apiKey, undefined);
		assert.equal(onDisk.providers.rich.headers, undefined);
		assert.equal(onDisk.providers.rich.authHeader, undefined);
		assert.deepEqual(onDisk.providers.rich.compat, { supportsStore: false });
		assert.deepEqual(onDisk.providers.rich.modelOverrides, { m1: { name: "Override" } });

		// Editing model preserves cost field
		await upsertModels(
			{ providerId: "rich", model: { id: "m1", contextWindow: 200_000, reasoning: true } },
			{ agentDir: dir },
		);
		const afterModelEdit = JSON.parse(await readFile(modelsPath, "utf8"));
		assert.equal(afterModelEdit.providers.rich.models[0].contextWindow, 200_000);
		assert.equal(afterModelEdit.providers.rich.models[0].reasoning, true);
		assert.deepEqual(afterModelEdit.providers.rich.models[0].input, ["text", "image"]);
		assert.deepEqual(afterModelEdit.providers.rich.models[0].cost, {
			input: 2.5,
			output: 10,
			cacheRead: 0.25,
			cacheWrite: 0,
		});
	} finally {
		await cleanup();
	}
});

test("provider rename migrates models, defaultProvider, and auth.json, and rejects collisions", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await upsertProvider(
			{
				providerId: "old-id",
				name: "Old Name",
				baseUrl: "https://old.example.com/v1",
				api: "openai-completions",
				setDefault: true,
			},
			{ agentDir: dir },
		);
		await setProviderAuth({ providerId: "old-id", apiKey: "sk-auth-migrated" }, { agentDir: dir });
		await upsertModels({ providerId: "old-id", model: { id: "m-one" } }, { agentDir: dir });
		await upsertProvider({ providerId: "taken-id", baseUrl: "https://taken.example.com/v1" }, { agentDir: dir });

		// Collision rejected
		await assert.rejects(
			() => upsertProvider({ previousProviderId: "old-id", providerId: "taken-id" }, { agentDir: dir }),
			(err: any) => err?.code === "invalid_params",
		);

		const renamed: any = await upsertProvider(
			{ previousProviderId: "old-id", providerId: "new-id", name: "New Name" },
			{ agentDir: dir },
		);
		assert.equal(renamed.renamedFrom, "old-id");
		assert.equal(renamed.provider.id, "new-id");
		assert.equal(renamed.provider.hasAuthJsonCredential, true);
		assert.equal(renamed.provider.models.length, 1);
		assert.equal(renamed.defaultProvider, "new-id");

		const authOnDisk = JSON.parse(await readFile(join(dir, "auth.json"), "utf8"));
		assert.equal(authOnDisk["old-id"], undefined);
		assert.equal(authOnDisk["new-id"]?.key, "sk-auth-migrated");
	} finally {
		await cleanup();
	}
});

test("auth.json set/clear, saveToAuthJson, and authJsonShadowsModelsKey detection", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await upsertProvider(
			{
				providerId: "shadow-p",
				baseUrl: "https://s.example.com/v1",
				apiKey: "sk-models-literal",
			},
			{ agentDir: dir },
		);

		await setProviderAuth({ providerId: "shadow-p", apiKey: "sk-auth-override" }, { agentDir: dir });
		const listed1 = await listProviders({ agentDir: dir });
		const p1 = listed1.providers[0];
		assert.equal(p1.hasAuthJsonCredential, true);
		assert.equal(p1.authJsonShadowsModelsKey, true);
		assert.ok(p1.authWarning?.includes("auth.json"));

		await clearProviderAuth({ providerId: "shadow-p" }, { agentDir: dir });
		const listed2 = await listProviders({ agentDir: dir });
		const p2 = listed2.providers[0];
		assert.equal(p2.hasAuthJsonCredential, false);
		assert.equal(p2.authJsonShadowsModelsKey, false);
		assert.equal(p2.authSource, "literal");

		// saveToAuthJson keeps literal secret out of models.json
		await upsertProvider(
			{
				providerId: "auth-only",
				baseUrl: "https://authonly.example.com/v1",
				apiKey: "sk-secret-in-auth-only",
				saveToAuthJson: true,
			},
			{ agentDir: dir },
		);
		const modelsDoc = JSON.parse(await readFile(join(dir, "models.json"), "utf8"));
		assert.equal(modelsDoc.providers["auth-only"].apiKey, undefined);
		const authDoc = JSON.parse(await readFile(join(dir, "auth.json"), "utf8"));
		assert.equal(authDoc["auth-only"]?.key, "sk-secret-in-auth-only");
	} finally {
		await cleanup();
	}
});

test("mapRemoteModel extracts vision modalities and OpenRouter pricing, and fetchRemoteModels deduplicates preserving order", async () => {
	const mapped = mapRemoteModel({
		id: "anthropic/claude-sonnet-4",
		name: "Claude Sonnet 4",
		context_length: 200_000,
		top_provider: { max_completion_tokens: 16_384 },
		architecture: { modality: "text+image->text" },
		supported_parameters: ["reasoning", "temperature"],
		pricing: { prompt: "0.000003", completion: "0.000015", input_cache_read: "0.0000003" },
	});
	assert.ok(mapped);
	assert.deepEqual(mapped.input, ["text", "image"]);
	assert.equal(mapped.reasoning, true);
	assert.equal(mapped.maxTokens, 16_384);
	assert.deepEqual(mapped.cost, { input: 3, output: 15, cacheRead: 0.3, cacheWrite: 0 });

	const { dir, cleanup } = await makeTempDir();
	try {
		const res: any = await fetchRemoteModels(
			{ baseUrl: "https://dedup.example.com/v1", apiKey: "sk-1" },
			async () => ({
				ok: true,
				status: 200,
				text: async () =>
					JSON.stringify({
						data: [{ id: "zeta" }, { id: "alpha" }, { id: "zeta" }],
					}),
			}),
			{ agentDir: dir },
		);
		assert.deepEqual(
			res.models.map((m: any) => m.id),
			["zeta", "alpha"],
		);
	} finally {
		await cleanup();
	}
});

test("DaemonBridge routes providers.testConnection/setAuth/clearAuth and refreshes catalog on all attached sessions", async () => {
	const { dir, cleanup } = await makeTempDir();
	try {
		await withEnv({ PA_DESKTOP_AGENT_DIR: dir }, async () => {
			const catalogCalls: string[] = [];
			const fakeClient = {
				isConnected: true,
				connect: async () => {},
				close: () => {},
				request: async (cmd: { type: string; activeSessionId?: string }) => {
					if (cmd.type === "get_model_catalog" && cmd.activeSessionId) {
						catalogCalls.push(cmd.activeSessionId);
					}
					return { success: true, data: {} };
				},
				onClose: () => () => {},
			};
			const bridge = new DaemonBridge({
				createClient: () => fakeClient as any,
				ensureDaemon: async () => {},
				attach: async () => {
					throw new Error("unused");
				},
			});
			(bridge as any).client = fakeClient;
			(bridge as any).clientSocketPath = (bridge as any).socketPath;
			(bridge as any).primary = { activeSessionId: "sess-1" };
			(bridge as any).sessions.set("sess-1", { activeSessionId: "sess-1" });
			(bridge as any).sessions.set("sess-2", { activeSessionId: "sess-2" });

			await bridge.handleRequest("providers.upsert", {
				providerId: "bridge-p",
				baseUrl: "https://example.invalid/v1",
				apiKey: "BRIDGE_UNSET_ENV_KEY",
			});
			assert.deepEqual(catalogCalls.sort(), ["sess-1", "sess-2"]);

			catalogCalls.length = 0;
			const authSet: any = await bridge.handleRequest("providers.setAuth", {
				providerId: "bridge-p",
				apiKey: "sk-bridge-secret",
			});
			assert.equal(authSet.saved, true);
			assert.equal(authSet.provider.hasAuthJsonCredential, true);
			assert.deepEqual(catalogCalls.sort(), ["sess-1", "sess-2"]);

			const authCleared: any = await bridge.handleRequest("providers.clearAuth", {
				providerId: "bridge-p",
			});
			assert.equal(authCleared.saved, true);
			assert.equal(authCleared.provider.hasAuthJsonCredential, false);

			// providers.testConnection fails fast on unset env key via bridge
			const testRes: any = await bridge.handleRequest("providers.testConnection", {
				providerId: "bridge-p",
				baseUrl: "https://example.invalid/v1",
				apiKey: "BRIDGE_UNSET_ENV_KEY",
			});
			assert.equal(testRes.ok, false);
			assert.ok(testRes.error.includes("BRIDGE_UNSET_ENV_KEY"));
		});
	} finally {
		await cleanup();
	}
});
