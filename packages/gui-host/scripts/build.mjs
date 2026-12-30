import * as esbuild from "esbuild";
import { dirname, resolve } from "node:path";
import { existsSync, lstatSync, mkdirSync, symlinkSync, unlinkSync } from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const pkgDir = resolve(__dirname, "..");
const caDistDir = resolve(pkgDir, "../coding-agent/dist");

/** Redirect "../../coding-agent/src/<path>.js" imports to external dist/*.js files. */
const codingAgentExternalPlugin = {
	name: "coding-agent-external-dist",
	setup(build) {
		build.onResolve({ filter: /coding-agent[\\/]src[\\/]/ }, (args) => {
			const m = args.path.match(/coding-agent[\\/]src[\\/](.+)\.js$/);
			if (!m) return null;
			const distPath = resolve(caDistDir, m[1] + ".js");
			if (!existsSync(distPath)) {
				throw new Error(`coding-agent dist module missing: ${distPath}. Run build for packages/coding-agent first.`);
			}
			// External relative import resolved from outdir root; packager places gui-host at staging root.
			return { path: "./runtime/dist/" + m[1] + ".js", external: true };
		});
	},
};

const outFile = process.argv[2] || resolve(pkgDir, "dist", "gui-host.mjs");
await esbuild.build({
	entryPoints: [resolve(pkgDir, "src", "main.ts")],
	bundle: true,
	platform: "node",
	format: "esm",
	outfile: outFile,
	plugins: [codingAgentExternalPlugin],
	external: ["@earendil-works/*"],
	packages: "external",
	banner: {
		js: 'import { createRequire as __guiHostCr } from "node:module"; const require = __guiHostCr(import.meta.url);',
	},
});
console.log(`[gui-host] built ${outFile}`);

// In development, link "<outDir>/runtime" -> packages/coding-agent so "./runtime/dist/..." resolves
// identically to the portable release layout (where runtime/dist is copied physically).
const outDir = dirname(outFile);
const runtimeLink = resolve(outDir, "runtime");
const repoCaDir = resolve(pkgDir, "../coding-agent");
if (outDir === resolve(pkgDir, "dist") && !existsSync(resolve(runtimeLink, "dist"))) {
	try {
		mkdirSync(outDir, { recursive: true });
		try {
			if (lstatSync(runtimeLink).isSymbolicLink()) {
				unlinkSync(runtimeLink);
			}
		} catch {
			// not an existing symlink
		}
		symlinkSync(repoCaDir, runtimeLink, process.platform === "win32" ? "junction" : "dir");
	} catch (err) {
		console.warn("[gui-host] could not create runtime link (only needed for non-portable dev runs):", String(err));
	}
}
