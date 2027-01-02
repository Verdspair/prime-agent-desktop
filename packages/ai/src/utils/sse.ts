/**
 * Consumes one SSE line terminated by `\r\n`, `\n`, or `\r`.
 *
 * When `flush` is false and the buffer ends with a trailing `\r`, waits for the
 * next chunk so a `\r\n` split across TCP/chunk boundaries is never misread as
 * `\r` followed by an empty `\n` event delimiter.
 */
export function consumeSseLine(text: string, flush = false): { line: string; rest: string } | null {
	const crIndex = text.indexOf("\r");
	const lfIndex = text.indexOf("\n");
	const lineBreakIndex = crIndex === -1 ? lfIndex : lfIndex === -1 ? crIndex : Math.min(crIndex, lfIndex);
	if (lineBreakIndex === -1) {
		return null;
	}

	if (text[lineBreakIndex] === "\r" && lineBreakIndex === text.length - 1 && !flush) {
		return null;
	}

	let nextIndex = lineBreakIndex + 1;
	if (text[lineBreakIndex] === "\r" && text[nextIndex] === "\n") {
		nextIndex += 1;
	}

	return {
		line: text.slice(0, lineBreakIndex),
		rest: text.slice(nextIndex),
	};
}
