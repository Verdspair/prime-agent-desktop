/** Node setTimeout 32-bit signed integer maximum delay in milliseconds. */
export const MAX_TIMEOUT_MS = 2_147_483_647;

/** Default grace window added to transport/supervisor timers so inner timeouts reply cleanly first. */
export const DEFAULT_TIMEOUT_GRACE_MS = 5_000;

/** Normalize a positive timeout in milliseconds into Node's 32-bit timer range. */
export function normalizeTimeoutMs(ms: unknown): number | undefined {
	if (typeof ms !== "number" || !Number.isFinite(ms) || ms <= 0) return undefined;
	return Math.min(Math.ceil(ms), MAX_TIMEOUT_MS);
}

/** Add a grace window to an already-normalized timeout without overflowing Node's 32-bit timer cap. */
export function addTimeoutGrace(timeoutMs: number, graceMs = DEFAULT_TIMEOUT_GRACE_MS): number {
	return Math.min(timeoutMs + graceMs, MAX_TIMEOUT_MS);
}

/**
 * Sleep helper that respects abort signal.
 */
export function sleep(ms: number, signal?: AbortSignal): Promise<void> {
	return new Promise((resolve, reject) => {
		if (signal?.aborted) {
			reject(new Error("Aborted"));
			return;
		}

		const timeout = setTimeout(resolve, ms);

		signal?.addEventListener("abort", () => {
			clearTimeout(timeout);
			reject(new Error("Aborted"));
		});
	});
}
