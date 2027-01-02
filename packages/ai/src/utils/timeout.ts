/** Unref a Node.js timer when available so idle/request timers never pin process exit. */
export function unrefTimer(timer: ReturnType<typeof setTimeout> | undefined): void {
	if (typeof timer === "object" && timer !== null && "unref" in timer && typeof timer.unref === "function") {
		timer.unref();
	}
}

export interface RequestTimeoutController {
	/** Combined AbortSignal that aborts on either caller abort or timeout expiry. */
	signal: AbortSignal | undefined;
	/** True only when the timeout fired (and not the caller's signal). */
	didTimeout(): boolean;
	/** Reset the inactivity timeout when stream progress arrives. */
	reset(): void;
	/** Clear timers and detach signal listeners. Always call in `finally`. */
	clear(): void;
	/** Create a descriptive Error for a timeout expiry. */
	timeoutError(): Error;
}

/**
 * Combines an optional caller `AbortSignal` with an optional `timeoutMs` timer.
 * Uses `.unref()` on the timer so it never keeps Node.js alive past process exit,
 * and distinguishes timeout aborts from user-initiated aborts.
 */
export function createTimeoutAbortController(
	callerSignal: AbortSignal | undefined,
	timeoutMs: number | undefined,
): RequestTimeoutController {
	if (timeoutMs === undefined || !Number.isFinite(timeoutMs) || timeoutMs <= 0) {
		return {
			signal: callerSignal,
			didTimeout: () => false,
			reset: () => {},
			clear: () => {},
			timeoutError: () => new Error("Request timed out"),
		};
	}

	const controller = new AbortController();
	let timedOut = false;
	let cleared = false;
	let timer: ReturnType<typeof setTimeout> | undefined;

	const makeTimeoutError = () => new Error(`Request timed out after ${timeoutMs}ms`);

	const arm = () => {
		if (cleared || controller.signal.aborted) return;
		if (timer !== undefined) {
			clearTimeout(timer);
		}
		timer = setTimeout(() => {
			if (cleared || controller.signal.aborted) return;
			timedOut = true;
			controller.abort(makeTimeoutError());
		}, timeoutMs);
		unrefTimer(timer);
	};

	const onCallerAbort = () => {
		if (timer !== undefined) {
			clearTimeout(timer);
			timer = undefined;
		}
		if (!controller.signal.aborted) {
			controller.abort(callerSignal?.reason ?? new Error("Request was aborted"));
		}
	};

	if (callerSignal) {
		if (callerSignal.aborted) {
			onCallerAbort();
		} else {
			callerSignal.addEventListener("abort", onCallerAbort, { once: true });
			arm();
		}
	} else {
		arm();
	}

	return {
		signal: controller.signal,
		didTimeout: () => timedOut && !callerSignal?.aborted,
		reset: () => {
			arm();
		},
		clear: () => {
			cleared = true;
			if (timer !== undefined) {
				clearTimeout(timer);
				timer = undefined;
			}
			callerSignal?.removeEventListener("abort", onCallerAbort);
		},
		timeoutError: makeTimeoutError,
	};
}

export function abortErrorFromSignal(signal: AbortSignal | undefined): Error {
	if (signal?.reason instanceof Error) {
		return signal.reason;
	}
	return new Error("Request was aborted");
}

export async function racePromiseWithSignal<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
	if (signal.aborted) {
		void promise.catch(() => undefined);
		throw abortErrorFromSignal(signal);
	}
	let onAbort: (() => void) | undefined;
	const abortPromise = new Promise<never>((_resolve, reject) => {
		onAbort = () => reject(abortErrorFromSignal(signal));
		signal.addEventListener("abort", onAbort, { once: true });
	});
	try {
		return await Promise.race([promise, abortPromise]);
	} catch (error) {
		// Prevent unhandled rejection if the underlying promise rejects after abort wins.
		void promise.catch(() => undefined);
		throw error;
	} finally {
		if (onAbort) signal.removeEventListener("abort", onAbort);
	}
}

export async function readStreamChunkWithSignal<T>(
	reader: ReadableStreamDefaultReader<T>,
	signal: AbortSignal | undefined,
): ReturnType<ReadableStreamDefaultReader<T>["read"]> {
	if (!signal) {
		return reader.read();
	}
	if (signal.aborted) {
		throw abortErrorFromSignal(signal);
	}
	return racePromiseWithSignal(reader.read(), signal);
}

/**
 * Iterates an AsyncIterable while racing each `.next()` call against an AbortSignal.
 * Guarantees stalled streams abort promptly even when the underlying SDK iterator
 * does not observe the AbortSignal after response headers arrive.
 */
export async function* iterateWithSignal<T>(
	iterable: AsyncIterable<T>,
	signal: AbortSignal | undefined,
	onChunk?: () => void,
): AsyncGenerator<T> {
	if (!signal) {
		for await (const item of iterable) {
			onChunk?.();
			yield item;
		}
		return;
	}

	const iterator = iterable[Symbol.asyncIterator]();
	try {
		while (true) {
			if (signal.aborted) {
				throw abortErrorFromSignal(signal);
			}
			const result = await racePromiseWithSignal(iterator.next(), signal);
			if (result.done) {
				return;
			}
			onChunk?.();
			yield result.value;
		}
	} finally {
		if (iterator.return) {
			if (signal.aborted) {
				// Do not await iterator.return() on an aborted/stalled iterator:
				// JS async generators queue .return() behind a pending .next() and would hang.
				try {
					void Promise.resolve(iterator.return()).catch(() => undefined);
				} catch {
					// Ignore synchronous cleanup failures on abort/timeout.
				}
			} else {
				try {
					await iterator.return();
				} catch {
					// Ignore iterator cleanup failures.
				}
			}
		}
	}
}
