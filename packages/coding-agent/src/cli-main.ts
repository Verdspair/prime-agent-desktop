import { enableCompileCache } from "node:module";
import type { Dispatcher, Agent as UndiciAgent, EnvHttpProxyAgent as UndiciEnvHttpProxyAgent } from "undici";
import { maybeStartDaemonEarly } from "./cli/daemon-launch.js";
import {
	closeOwnedSessionWorkerOwnerWatch,
	installOwnedSessionWorkerOwnerWatch,
	isOwnedSessionWorkerProcess,
	maybeRunOwnedSessionWorkerFrontend,
} from "./cli/owned-session-worker.js";
import { runRuntimeBootstrap } from "./cli/runtime-bootstrap.js";
import { APP_NAME } from "./config.js";

const SUPPORTED_PROXY_PROTOCOLS = new Set(["http:", "https:", "socks:", "socks5:"]);

export interface NormalizedProxyResult {
	url?: string;
	error?: string;
}

/**
 * Normalize a proxy environment variable value into a URL accepted by undici's ProxyAgent.
 * Accepts scheme-less `host:port` values (as curl/git/Python allow) by prepending `http://`,
 * and returns an error description for malformed URLs or unsupported protocols instead of throwing.
 */
export function normalizeProxyUrl(raw: string | undefined): NormalizedProxyResult {
	const trimmed = raw?.trim();
	if (!trimmed) {
		return {};
	}
	// Require `://` to recognize an explicit scheme so values like `localhost:7890` or
	// `user:pass@proxy.local:8080` are treated as scheme-less HTTP proxies rather than
	// bogus `localhost:` / `user:` schemes.
	const candidate = /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(trimmed) ? trimmed : `http://${trimmed}`;
	let parsed: URL;
	try {
		parsed = new URL(candidate);
	} catch {
		return { error: `invalid proxy URL "${trimmed}"` };
	}
	if (!SUPPORTED_PROXY_PROTOCOLS.has(parsed.protocol)) {
		return { error: `unsupported proxy protocol "${parsed.protocol}" in "${trimmed}"` };
	}
	if (!parsed.hostname) {
		return { error: `missing hostname in proxy URL "${trimmed}"` };
	}
	if ((parsed.pathname && parsed.pathname !== "/") || parsed.search || parsed.hash) {
		return { error: `proxy URL must not include path, query, or hash: "${trimmed}"` };
	}
	return { url: parsed.href };
}

export interface CliDispatcherDependencies {
	Agent: typeof UndiciAgent;
	EnvHttpProxyAgent: typeof UndiciEnvHttpProxyAgent;
}

/**
 * Build the global undici dispatcher for the CLI without crashing on scheme-less or malformed
 * `HTTP_PROXY`/`HTTPS_PROXY` environment variables.
 */
export function createCliGlobalDispatcher(
	deps: CliDispatcherDependencies,
	env: NodeJS.ProcessEnv = process.env,
	onWarning: (message: string) => void = (message) => console.warn(message),
): Dispatcher {
	const baseOptions = { bodyTimeout: 0, headersTimeout: 0 };
	const rawHttpProxy = env.http_proxy ?? env.HTTP_PROXY;
	const rawHttpsProxy = env.https_proxy ?? env.HTTPS_PROXY;
	const noProxy = env.no_proxy ?? env.NO_PROXY;

	const httpResult = normalizeProxyUrl(rawHttpProxy);
	if (httpResult.error) {
		onWarning(`[prime-agent] Ignoring invalid HTTP_PROXY: ${httpResult.error}`);
	}
	const httpsResult = normalizeProxyUrl(rawHttpsProxy);
	if (httpsResult.error) {
		onWarning(`[prime-agent] Ignoring invalid HTTPS_PROXY: ${httpsResult.error}`);
	}

	const httpProxy = httpResult.url ?? "";
	const httpsProxy = httpsResult.url ?? "";
	if (!httpProxy && !httpsProxy) {
		return new deps.Agent(baseOptions);
	}

	try {
		return new deps.EnvHttpProxyAgent({
			...baseOptions,
			httpProxy,
			httpsProxy,
			...(env !== process.env ? { noProxy: noProxy ?? "" } : {}),
		});
	} catch (error) {
		const reason = error instanceof Error ? error.message : String(error);
		onWarning(`[prime-agent] Failed to configure HTTP proxy; falling back to direct connections: ${reason}`);
		return new deps.Agent(baseOptions);
	}
}

export async function runCli(): Promise<void> {
	try {
		enableCompileCache?.();
	} catch {
		// Read-only cache dir; startup just skips the cache.
	}

	process.title = APP_NAME;
	process.env.PI_CODING_AGENT = "true";
	process.emitWarning = (() => {}) as typeof process.emitWarning;

	installOwnedSessionWorkerOwnerWatch();

	const args = process.argv.slice(2);
	if (args.length === 1 && args[0] === "--prime-agent-bootstrap") {
		try {
			await runRuntimeBootstrap();
		} catch (error) {
			console.error(error instanceof Error ? error.message : String(error));
			process.exitCode = 1;
		} finally {
			closeOwnedSessionWorkerOwnerWatch();
		}
		return;
	}
	const handledByOwnedWorker = await maybeRunOwnedSessionWorkerFrontend(args);
	if (!handledByOwnedWorker) {
		if (!isOwnedSessionWorkerProcess()) {
			// Boot a cold daemon concurrently with this process's heavy imports.
			maybeStartDaemonEarly(process.argv.slice(2));
		}
		const [{ Agent, EnvHttpProxyAgent, setGlobalDispatcher }, { main }] = await Promise.all([
			import("undici"),
			import("./main.js"),
		]);

		// undici's 300s body/headers timeouts abort long local-LLM SSE stalls; provider
		// SDKs enforce their own deadlines via retry.provider.timeoutMs.
		setGlobalDispatcher(createCliGlobalDispatcher({ Agent, EnvHttpProxyAgent }));

		try {
			await main(process.argv.slice(2));
		} finally {
			closeOwnedSessionWorkerOwnerWatch();
		}
	}
}
