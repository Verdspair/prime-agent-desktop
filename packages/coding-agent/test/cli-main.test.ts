import { Agent, EnvHttpProxyAgent } from "undici";
import { describe, expect, it } from "vitest";
import { createCliGlobalDispatcher, normalizeProxyUrl } from "../src/cli-main.js";

describe("normalizeProxyUrl", () => {
	it("returns empty result for unset or blank values", () => {
		expect(normalizeProxyUrl(undefined)).toEqual({});
		expect(normalizeProxyUrl("")).toEqual({});
		expect(normalizeProxyUrl("   \t  ")).toEqual({});
	});

	it("accepts valid http, https, socks, and socks5 URLs", () => {
		expect(normalizeProxyUrl("http://127.0.0.1:7890")).toEqual({ url: "http://127.0.0.1:7890/" });
		expect(normalizeProxyUrl("https://proxy.example.com:8443")).toEqual({ url: "https://proxy.example.com:8443/" });
		expect(normalizeProxyUrl("socks5://127.0.0.1:1080")).toEqual({ url: "socks5://127.0.0.1:1080" });
		expect(normalizeProxyUrl("socks://127.0.0.1:1080")).toEqual({ url: "socks://127.0.0.1:1080" });
		expect(normalizeProxyUrl("http://user:pass@127.0.0.1:7890")).toEqual({ url: "http://user:pass@127.0.0.1:7890/" });
		expect(normalizeProxyUrl("http://[::1]:7890")).toEqual({ url: "http://[::1]:7890/" });
	});

	it("normalizes scheme-less host:port proxy values by prepending http://", () => {
		expect(normalizeProxyUrl("127.0.0.1:7890")).toEqual({ url: "http://127.0.0.1:7890/" });
		expect(normalizeProxyUrl("localhost:8080")).toEqual({ url: "http://localhost:8080/" });
		expect(normalizeProxyUrl("proxy.corp.local:3128")).toEqual({ url: "http://proxy.corp.local:3128/" });
		expect(normalizeProxyUrl("user:secret@proxy.corp.local:3128")).toEqual({
			url: "http://user:secret@proxy.corp.local:3128/",
		});
		expect(normalizeProxyUrl("[::1]:7890")).toEqual({ url: "http://[::1]:7890/" });
	});

	it("rejects malformed URLs, unsupported schemes, and path/query/hash suffixes without throwing", () => {
		for (const raw of [
			"http://",
			"://broken",
			"http://127.0.0.1:99999",
			"not a proxy url",
			"ftp://127.0.0.1:21",
			"socks5h://127.0.0.1:1080",
			"http://127.0.0.1:7890/subpath",
			"http://127.0.0.1:7890?a=1",
			"socks5://",
		]) {
			const result = normalizeProxyUrl(raw);
			expect(result.url).toBeUndefined();
			expect(result.error).toBeTruthy();
		}
	});
});

describe("createCliGlobalDispatcher", () => {
	it("returns a direct Agent when no proxy environment variables are set", async () => {
		const warnings: string[] = [];
		const dispatcher = createCliGlobalDispatcher({ Agent, EnvHttpProxyAgent }, {}, (msg) => warnings.push(msg));
		try {
			expect(dispatcher).toBeInstanceOf(Agent);
			expect(warnings).toEqual([]);
		} finally {
			await dispatcher.close();
		}
	});

	it("builds EnvHttpProxyAgent for valid and scheme-less HTTP_PROXY/HTTPS_PROXY values", async () => {
		const warnings: string[] = [];
		const dispatcher = createCliGlobalDispatcher(
			{ Agent, EnvHttpProxyAgent },
			{
				HTTP_PROXY: "127.0.0.1:7890",
				HTTPS_PROXY: "https://proxy.example.com:8443",
				NO_PROXY: "localhost,127.0.0.1",
			},
			(msg) => warnings.push(msg),
		);
		try {
			expect(dispatcher).toBeInstanceOf(EnvHttpProxyAgent);
			expect(warnings).toEqual([]);
		} finally {
			await dispatcher.close();
		}
	});

	it("warns and falls back to direct Agent when all configured proxy variables are malformed", async () => {
		const warnings: string[] = [];
		const dispatcher = createCliGlobalDispatcher(
			{ Agent, EnvHttpProxyAgent },
			{ HTTP_PROXY: "http://127.0.0.1:99999", HTTPS_PROXY: "ftp://proxy:21" },
			(msg) => warnings.push(msg),
		);
		try {
			expect(dispatcher).toBeInstanceOf(Agent);
			expect(warnings).toHaveLength(2);
			expect(warnings[0]).toContain("Ignoring invalid HTTP_PROXY");
			expect(warnings[1]).toContain("Ignoring invalid HTTPS_PROXY");
		} finally {
			await dispatcher.close();
		}
	});

	it("keeps the valid proxy while warning on an invalid sibling proxy", async () => {
		const warnings: string[] = [];
		const dispatcher = createCliGlobalDispatcher(
			{ Agent, EnvHttpProxyAgent },
			{ HTTP_PROXY: "127.0.0.1:7890", HTTPS_PROXY: "socks5h://127.0.0.1:1080" },
			(msg) => warnings.push(msg),
		);
		try {
			expect(dispatcher).toBeInstanceOf(EnvHttpProxyAgent);
			expect(warnings).toHaveLength(1);
			expect(warnings[0]).toContain("Ignoring invalid HTTPS_PROXY");
		} finally {
			await dispatcher.close();
		}
	});

	it("falls back to direct Agent if EnvHttpProxyAgent construction throws unexpectedly", async () => {
		const warnings: string[] = [];
		class ThrowingEnvHttpProxyAgent {
			constructor() {
				throw new TypeError("simulated proxy agent failure");
			}
		}
		const dispatcher = createCliGlobalDispatcher(
			{ Agent, EnvHttpProxyAgent: ThrowingEnvHttpProxyAgent as unknown as typeof EnvHttpProxyAgent },
			{ HTTPS_PROXY: "http://127.0.0.1:7890" },
			(msg) => warnings.push(msg),
		);
		try {
			expect(dispatcher).toBeInstanceOf(Agent);
			expect(warnings).toHaveLength(1);
			expect(warnings[0]).toContain("falling back to direct connections");
		} finally {
			await dispatcher.close();
		}
	});
});
