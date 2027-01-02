/**
 * Decode a Base64URL string (RFC 4648 §5, used by JWT headers/payloads) to UTF-8 text.
 * Standard `atob()` rejects `-` and `_` and requires valid Base64 padding/alphabet.
 */
export function decodeBase64Url(input: string): string {
	const normalized = input.replace(/-/g, "+").replace(/_/g, "/");
	const remainder = normalized.length % 4;
	if (remainder === 1) {
		throw new Error("Invalid Base64URL string length");
	}
	const padded = remainder === 0 ? normalized : normalized + "=".repeat(4 - remainder);
	const binary = atob(padded);
	const bytes = new Uint8Array(binary.length);
	for (let i = 0; i < binary.length; i++) {
		bytes[i] = binary.charCodeAt(i);
	}
	return new TextDecoder().decode(bytes);
}
