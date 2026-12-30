import fs from "node:fs";

import path from "node:path";

import crypto from "node:crypto";

import os from "node:os";

import { execFileSync } from "node:child_process";

import { fileURLToPath } from "node:url";



const __dirname = path.dirname(fileURLToPath(import.meta.url));

const repoRoot = path.resolve(__dirname, "../../..");

const codingAgentDir = path.join(repoRoot, "packages", "coding-agent");

const guiHostDir = path.join(repoRoot, "packages", "gui-host");

const protoRoot = process.env.PA_PROTO_DIR || path.resolve(repoRoot, "packages", "desktop");

const releaseStage = process.env.PA_RELEASE_STAGE || path.join(os.tmpdir(), "prime-agent-desktop-pack");

const pkgVersion = process.env.PA_DESKTOP_VERSION || JSON.parse(fs.readFileSync(path.join(__dirname, "..", "package.json"), "utf8")).version;
const stageName = `prime-agent-desktop-${pkgVersion}-win-x64`;

const stagingDir = path.join(releaseStage, stageName);

const guiHostOut = path.join(stagingDir, "prime-agent-gui-host.mjs");



function copyDirFiltered(src, dst, filter) {

	fs.cpSync(src, dst, { recursive: true, dereference: true, filter });

}



function copyPackageDir(srcPkgDir, dstPkgDir) {

	fs.mkdirSync(dstPkgDir, { recursive: true });

	fs.cpSync(srcPkgDir, dstPkgDir, {

		recursive: true,

		dereference: true,

		filter: (s) => {

			const base = path.basename(s);

			if (base === "node_modules" || base === ".git" || base === ".venv" || base === ".pytest_cache" || base === "__pycache__") return false;

			return true;

		},

	});

}



// 1. Clean staging dir and build gui-host directly into staging root.

fs.rmSync(stagingDir, { recursive: true, force: true });

fs.mkdirSync(stagingDir, { recursive: true });

execFileSync(process.execPath, [path.join(guiHostDir, "scripts", "build.mjs"), guiHostOut], {

	stdio: "inherit",

});



// 2. Executable: prefer release native binary, fall back to debug.

const exeCandidates = [

	path.join(repoRoot, "packages", "desktop", "target", "release", "prime-agent-desktop.exe"),

	path.join(repoRoot, "packages", "desktop", "target", "release", "pa-gui-proto-native.exe"),

	path.join(protoRoot, "target", "release", "pa-gui-proto-native.exe"),

	path.join(protoRoot, "target", "debug", "pa-gui-proto-native.exe"),

];

const exeSrc = exeCandidates.find((p) => fs.existsSync(p));

if (!exeSrc) throw new Error("No prime-agent-desktop release executable found");

fs.copyFileSync(exeSrc, path.join(stagingDir, "prime-agent-desktop.exe"));

console.log(`[pack] exe source: ${exeSrc}`);



// 3. Assets (exclude gui_prefs.json).

copyDirFiltered(path.join(protoRoot, "assets"), path.join(stagingDir, "assets"), (s) => !["gui_prefs.json", "theme_pref.json", "sidebar_prefs.json", "recent_workspaces.json", "gui-desktop-prefs.json"].includes(path.basename(s)));



// 4. Runtime directory.

const runtimeDir = path.join(stagingDir, "runtime");

fs.mkdirSync(runtimeDir, { recursive: true });

fs.copyFileSync(path.join(codingAgentDir, "package.json"), path.join(runtimeDir, "package.json"));

const runtimeSkipNames = new Set([".venv", ".pytest_cache", "__pycache__", ".git"]);
const runtimeFilter = (s) => !runtimeSkipNames.has(path.basename(s));

copyDirFiltered(path.join(codingAgentDir, "dist"), path.join(runtimeDir, "dist"), runtimeFilter);

if (fs.existsSync(path.join(codingAgentDir, "skills"))) {

	copyDirFiltered(path.join(codingAgentDir, "skills"), path.join(runtimeDir, "skills"), runtimeFilter);

}

const rootRuntime = path.join(repoRoot, "prime-agent-runtime");

if (fs.existsSync(rootRuntime)) {

	copyDirFiltered(rootRuntime, path.join(runtimeDir, "prime-agent-runtime"), runtimeFilter);

}



// 5. Collect external npm dependencies recursively from workspace node_modules.

const workspacePkgDirs = [

	codingAgentDir,

	path.join(repoRoot, "packages", "ai"),

	path.join(repoRoot, "packages", "agent"),

	path.join(repoRoot, "packages", "tui"),

];

const workspaceByName = new Map();

for (const dir of workspacePkgDirs) {

	const pkg = JSON.parse(fs.readFileSync(path.join(dir, "package.json"), "utf8"));

	workspaceByName.set(pkg.name, dir);

}



const collected = new Set();

function resolvePackageDir(pkgName, fromDirs) {

	for (const base of fromDirs) {

		const cand = path.join(base, "node_modules", ...pkgName.split("/"));

		if (fs.existsSync(path.join(cand, "package.json"))) {

			return fs.realpathSync(cand);

		}

	}

	const rootCand = path.join(repoRoot, "node_modules", ...pkgName.split("/"));

	if (fs.existsSync(path.join(rootCand, "package.json"))) {

		return fs.realpathSync(rootCand);

	}

	return null;

}



const queue = [{ name: "@earendil-works/pi-coding-agent", from: codingAgentDir }];

while (queue.length > 0) {

	const item = queue.shift();

	const key = item.name;

	if (collected.has(key)) continue;

	collected.add(key);



	let pkgDir = workspaceByName.get(key) || resolvePackageDir(key, [item.from]);

	if (!pkgDir) {

		console.warn(`[pack] WARNING: cannot resolve dependency ${key} (from ${item.from})`);

		continue;

	}

	const pkgJsonPath = path.join(pkgDir, "package.json");

	if (!fs.existsSync(pkgJsonPath) && workspaceByName.has(key)) {

		pkgDir = path.join(pkgDir, "..", "..");

	}

	const pkg = JSON.parse(fs.readFileSync(path.join(workspaceByName.get(key) || pkgDir, "package.json"), "utf8"));

	const dst = path.join(stagingDir, "node_modules", ...key.split("/"));

	console.log(`[pack] dep ${key} <- ${pkgDir}`);

	copyPackageDir(pkgDir, dst);



	const deps = Object.assign({}, pkg.dependencies || {}, pkg.optionalDependencies || {});

	for (const depName of Object.keys(deps)) {

		const resolvedDep = workspaceByName.has(depName)

			? workspaceByName.get(depName)

			: resolvePackageDir(depName, [pkgDir]);

		if (!resolvedDep) {

			// Optional native packages for other platforms are allowed to be absent.

			if (pkg.optionalDependencies && pkg.optionalDependencies[depName]) continue;

			console.warn(`[pack] missing dep ${depName} required by ${key}`);

		}

		queue.push({ name: depName, from: pkgDir });

	}

}



// 6. Launch scripts (pure ASCII, CRLF).

const guiHostCmd = [

	"@echo off",

	"setlocal",

	'cd /d "%~dp0"',

	"set PA_GUI_PIPE=\\\\.\\pipe\\prime-agent-gui-desktop",

	"set PA_DAEMON_SOCKET=\\\\.\\pipe\\prime-agent-desktop-daemon",

	'if exist "%~dp0runtime\\dist\\bundle\\cli.js" (set "PA_CLI_ENTRY=%~dp0runtime\\dist\\bundle\\cli.js") else (set "PA_CLI_ENTRY=%~dp0runtime\\dist\\cli.js")',

	'set "PRIME_AGENT_KERNEL_VENV=%USERPROFILE%\\.local\\share\\prime-agent-desktop\\kernel-venv"',

	'if defined PA_KERNEL_PYTHON set "PRIME_AGENT_KERNEL_PYTHON=%PA_KERNEL_PYTHON%"',
	'if not defined PRIME_AGENT_KERNEL_PYTHON if exist "%PRIME_AGENT_KERNEL_VENV%\\Scripts\\python.exe" set "PRIME_AGENT_KERNEL_PYTHON=%PRIME_AGENT_KERNEL_VENV%\\Scripts\\python.exe"',

	'node "%~dp0prime-agent-gui-host.mjs"',

	"",

].join("\r\n");

fs.writeFileSync(path.join(stagingDir, "prime-agent-gui-host.cmd"), guiHostCmd, "ascii");



const startDesktopCmd = [

	"@echo off",

	"setlocal",

	'cd /d "%~dp0"',

	'set "PRIME_AGENT_GUI_HOST_MJS=%~dp0prime-agent-gui-host.mjs"',

	'set "PA_GUI_HOST_SCRIPT=%~dp0prime-agent-gui-host.mjs"',

	'start "prime-agent-gui-host" /min cmd /c ""%~dp0prime-agent-gui-host.cmd""',

	'start "" "%~dp0prime-agent-desktop.exe"',

	"",

].join("\r\n");

fs.writeFileSync(path.join(stagingDir, "start-prime-agent-desktop.cmd"), startDesktopCmd, "ascii");

const vbsLines = [
	"Option Explicit",
	"Dim sh, fso, appDir, agentHome, cliEntry, kvVenv, kvPy",
	"Set sh = CreateObject(\"WScript.Shell\")",
	"Set fso = CreateObject(\"Scripting.FileSystemObject\")",
	"appDir = fso.GetParentFolderName(WScript.ScriptFullName)",
	"agentHome = sh.ExpandEnvironmentStrings(\"%USERPROFILE%\") & \"\\.local\\share\\prime-agent-desktop\\agent-home\"",
	"kvVenv = sh.ExpandEnvironmentStrings(\"%USERPROFILE%\") & \"\\.local\\share\\prime-agent-desktop\\kernel-venv\"",
	"kvPy = kvVenv & \"\\Scripts\\python.exe\"",
	"if fso.FileExists(appDir & \"\\runtime\\dist\\bundle\\cli.js\") then",
	"\tcliEntry = appDir & \"\\runtime\\dist\\bundle\\cli.js\"",
	"else",
	"\tcliEntry = appDir & \"\\runtime\\dist\\cli.js\"",
	"end if",
	"sh.CurrentDirectory = appDir",
	"sh.Environment(\"PROCESS\").Item(\"PA_GUI_HOST_SCRIPT\") = appDir & \"\\prime-agent-gui-host.mjs\"",
	"sh.Environment(\"PROCESS\").Item(\"PA_GUI_PIPE\") = \"\\\\.\\pipe\\prime-agent-gui-desktop\"",
	"sh.Environment(\"PROCESS\").Item(\"PA_DAEMON_SOCKET\") = \"\\\\.\\pipe\\prime-agent-desktop-daemon\"",
	"sh.Environment(\"PROCESS\").Item(\"PA_CLI_ENTRY\") = cliEntry",
	"sh.Environment(\"PROCESS\").Item(\"PRIME_AGENT_CODING_AGENT_DIR\") = agentHome",
	"sh.Environment(\"PROCESS\").Item(\"PA_DESKTOP_AGENT_DIR\") = agentHome",
	"sh.Environment(\"PROCESS\").Item(\"PRIME_AGENT_SESSION_DIR\") = agentHome & \"\\sessions\"",
	"sh.Environment(\"PROCESS\").Item(\"PA_DESKTOP_MODE\") = \"1\"",
	"sh.Environment(\"PROCESS\").Item(\"PRIME_AGENT_KERNEL_VENV\") = kvVenv",
	"if fso.FileExists(kvPy) then",
	"\tsh.Environment(\"PROCESS\").Item(\"PRIME_AGENT_KERNEL_PYTHON\") = kvPy",
	"end if",
	"sh.Environment(\"PROCESS\").Item(\"PYTHONUTF8\") = \"1\"",
	"sh.Run Chr(34) & appDir & \"\\prime-agent-desktop.exe\" & Chr(34), 1, False",
	"",
].join("\r\n");

fs.writeFileSync(path.join(stagingDir, "Prime Agent Desktop.vbs"), vbsLines, "ascii");




// 7. Manifest of key files.

function sha256File(p) {

	return crypto.createHash("sha256").update(fs.readFileSync(p)).digest("hex");

}

const keyRel = [

	"prime-agent-desktop.exe",

	"prime-agent-gui-host.mjs",

	"prime-agent-gui-host.cmd",

	"start-prime-agent-desktop.cmd",
	"Prime Agent Desktop.vbs",

	"runtime/package.json",

	"runtime/dist/cli.js",

	"runtime/dist/bundle/cli.js",

];

const files = {};

for (const rel of keyRel) {

	const p = path.join(stagingDir, ...rel.split("/"));

	if (fs.existsSync(p)) {

		files[rel] = { size: fs.statSync(p).size, sha256: sha256File(p) };

	}

}

const manifest = {

	name: stageName,

	version: pkgVersion,

	platform: "win32",

	arch: "x64",

	exeSource: exeSrc.includes("release") ? "release" : "debug",

	runtimeDepsCount: collected.size,

	files,

};

fs.writeFileSync(path.join(stagingDir, "bundle-manifest.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");

console.log(`[pack] staging ready at ${stagingDir} (${collected.size} packages in node_modules)`);



// 8. Build zip archive via Python zipfile (ZIP_DEFLATED, compresslevel=6) with '/' separators.

const zipDir = path.join(repoRoot, "packages", "desktop", "release");

fs.mkdirSync(zipDir, { recursive: true });

const zipPath = path.join(zipDir, `${stageName}.zip`);

const zipPy = [

	"import sys, zipfile",

	"from pathlib import Path",

	"staging = Path(sys.argv[1])",

	"zip_path = Path(sys.argv[2])",

	"with zipfile.ZipFile(zip_path, 'w', compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:",

	"    for f in sorted(staging.rglob('*')):",

	"        if f.is_file():",

	"            zf.write(f, arcname=f'{staging.name}/{f.relative_to(staging).as_posix()}')",

	"print(f'[zip] {zip_path} ({zip_path.stat().st_size} bytes)')",

].join("\n");

function runPython(args) {
	if (process.platform === "win32") {
		execFileSync("python", args, { stdio: "inherit" });
		return;
	}
	try {
		execFileSync("python3", args, { stdio: "inherit" });
	} catch (err) {
		if (err && err.code === "ENOENT") {
			execFileSync("python", args, { stdio: "inherit" });
			return;
		}
		throw err;
	}
}

runPython(["-c", zipPy, stagingDir, zipPath]);

