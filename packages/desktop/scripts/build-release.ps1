#Requires -Version 5.1
<#
.SYNOPSIS
Builds a portable release bundle of Prime Agent Desktop 0.9.9.

.DESCRIPTION
1. Compiles the GPUI client with `rustup run nightly-2026-10-31 cargo build --release --bin prime-agent-desktop`.
2. Stages `prime-agent-desktop.exe` plus the `assets/` tree into `target/release-bundle`.
3. Bundles the TypeScript `gui-host` bridge to `prime-agent-gui-host.mjs` with esbuild
   (with a `tsgo` per-file transpile fallback) and writes `.cmd` / `.ps1` launchers.
4. Validates required assets, executable metadata, and writes `bundle-manifest.json`.
5. Optionally creates `prime-agent-desktop-0.9.9-win-x64.zip` for GitHub Releases.

.PARAMETER RepoRoot
Official prime-agent monorepo root that contains `packages/gui-host`.

.PARAMETER Toolchain
Rust toolchain override. Defaults to `nightly-2026-10-31` (required by GPUI).

.PARAMETER BinName
Cargo binary target name to build. Defaults to `prime-agent-desktop`.
The primary binary target is `prime-agent-desktop` (see `Cargo.toml`).

.PARAMETER Version
Release version string. Defaults to `0.9.9`.

.PARAMETER OutputDir
Staging directory. Defaults to `<project>/target/release-bundle`.

.PARAMETER SkipBuild
Skip `cargo build` and package an already-built binary from `target/release/`.

.PARAMETER NoZip
Do not create the release `.zip` archive.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File scripts/build-release.ps1
#>
[CmdletBinding()]
param(
    [string]$RepoRoot = "",
    [string]$Toolchain = "nightly-2026-10-31",
    [string]$BinName = "prime-agent-desktop",
    [string]$Version = "0.9.9",
    [string]$OutputDir = "",
    [switch]$SkipBuild,
    [switch]$NoZip
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$ProjectRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($RepoRoot)) {
    $RepoRoot = (Resolve-Path (Join-Path $ProjectRoot "..\..")).Path
}
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $ProjectRoot "target\release-bundle"
}

$PipeName = "\\.\pipe\prime-agent-gui"
$BuiltExe = Join-Path $ProjectRoot "target\release\$BinName.exe"
$BundleExe = Join-Path $OutputDir "prime-agent-desktop.exe"

Write-Host "== Prime Agent Desktop $Version release builder =="
Write-Host "Project root : $ProjectRoot"
Write-Host "Repo root    : $RepoRoot"
Write-Host "Toolchain    : $Toolchain"
Write-Host "Cargo target : $BinName"
Write-Host "Output dir   : $OutputDir"

# --- 1. Cargo release build ---
if (-not $SkipBuild) {
    Push-Location $ProjectRoot
    try {
        & rustup run $Toolchain cargo build --release --bin $BinName
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path -LiteralPath $BuiltExe -PathType Leaf)) {
    throw "Expected release executable not found: $BuiltExe"
}

# --- 2. Stage clean bundle directory ---
if (Test-Path -LiteralPath $OutputDir) {
    Remove-Item -LiteralPath $OutputDir -Recurse -Force
}
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
Copy-Item -LiteralPath $BuiltExe -Destination $BundleExe -Force

$AssetsSrc = Join-Path $ProjectRoot "assets"
$AssetsDst = Join-Path $OutputDir "assets"
if (-not (Test-Path -LiteralPath $AssetsSrc -PathType Container)) {
    throw "Assets directory not found: $AssetsSrc"
}
# Copy the runtime asset tree; skip local interactive preference state.
Copy-Item -LiteralPath $AssetsSrc -Destination $AssetsDst -Recurse -Force
$LocalPrefs = Join-Path $AssetsDst "gui_prefs.json"
if (Test-Path -LiteralPath $LocalPrefs) {
    Remove-Item -LiteralPath $LocalPrefs -Force
}

# --- 3. Bundle TypeScript gui-host bridge ---
$GuiHostSrcDir = Join-Path $RepoRoot "packages\gui-host\src"
$GuiHostEntry = Join-Path $GuiHostSrcDir "main.ts"
$BridgeBundle = Join-Path $OutputDir "prime-agent-gui-host.mjs"
$BridgeMode = "none"

if (Test-Path -LiteralPath $GuiHostEntry -PathType Leaf) {
    $EsbuildCandidates = @(
        (Join-Path $RepoRoot "node_modules\.bin\esbuild.cmd"),
        (Join-Path $RepoRoot "node_modules\.bin\esbuild")
    )
    $Esbuild = $EsbuildCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
    if ($Esbuild) {
        Write-Host "Bundling gui-host with esbuild..."
        $esbuildArgs = @(
            $GuiHostEntry,
            "--bundle",
            "--platform=node",
            "--format=esm",
            "--target=node22",
            "--packages=external",
            "--banner:js=import { createRequire as __paCreateRequire } from 'module'; const require = __paCreateRequire(import.meta.url);",
            "--outfile=$BridgeBundle"
        )
        & $Esbuild @esbuildArgs
        if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $BridgeBundle)) {
            $BridgeMode = "esbuild-bundle"
        } else {
            Write-Warning "esbuild failed (exit $LASTEXITCODE); trying per-file TypeScript transpile fallback."
        }
    }

    if ($BridgeMode -eq "none") {
        $TsgoCandidates = @(
            (Join-Path $RepoRoot "node_modules\.bin\tsgo.cmd"),
            (Join-Path $RepoRoot "node_modules\.bin\tsgo")
        )
        $Tsgo = $TsgoCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
        $BridgeOutDir = Join-Path $OutputDir "gui-host-dist"
        if ($Tsgo) {
            & $Tsgo -p (Join-Path $RepoRoot "packages\gui-host\tsconfig.json") --noEmit false --outDir $BridgeOutDir --rootDir $GuiHostSrcDir
            $CompiledMain = Join-Path $BridgeOutDir "main.js"
            if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $CompiledMain)) {
                Copy-Item -LiteralPath $CompiledMain -Destination $BridgeBundle -Force
                $BridgeMode = "tsgo-transpile"
            }
        }
    }
} else {
    Write-Warning "gui-host entry not found at $GuiHostEntry; launcher will fall back to tsx when available."
}

# Determine bridge launch target and node arguments.
if ($BridgeMode -ne "none" -and (Test-Path -LiteralPath $BridgeBundle)) {
    $BridgeTargetName = "prime-agent-gui-host.mjs"
} else {
    $BridgeTargetName = ""
}

# Bridge launcher .ps1: resolves local repo daemon entry and listens on the pipe Rust expects.
$BridgePs1 = Join-Path $OutputDir "prime-agent-gui-host.ps1"
$BridgePs1Content = @"
#Requires -Version 5.1
[CmdletBinding()]
param(
    [string]`$Pipe = "`$env:PRIME_AGENT_KERNEL_VENV",
    [string]`$DaemonCli = "`$env:PA_DAEMON_CLI_ENTRY"
)
if ([string]::IsNullOrWhiteSpace(`$Pipe)) { `$Pipe = "$PipeName" }
`$env:PRIME_AGENT_KERNEL_VENV = `$Pipe
if (-not [string]::IsNullOrWhiteSpace(`$DaemonCli)) {
    `$env:PA_DAEMON_CLI_ENTRY = `$DaemonCli
}
`$Here = Split-Path -Parent `$MyInvocation.MyCommand.Path
`$BundleMjs = Join-Path `$Here "prime-agent-gui-host.mjs"
`$TsxFallback = Join-Path "$RepoRoot" "packages\gui-host\src\main.ts"
if (Test-Path -LiteralPath `$BundleMjs) {
    & node `$BundleMjs --pipe `$Pipe @args
} elseif (Test-Path -LiteralPath `$TsxFallback) {
    & node (Join-Path "$RepoRoot" "node_modules\tsx\dist\cli.mjs") `$TsxFallback --pipe `$Pipe @args
} else {
    throw "No bundled bridge found at `$BundleMjs and tsx fallback unavailable."
}
exit `$LASTEXITCODE
"@
$BridgePs1Content | Set-Content -LiteralPath $BridgePs1 -Encoding UTF8

$BridgeCmd = Join-Path $OutputDir "prime-agent-gui-host.cmd"
$BridgeCmdContent = @"
@echo off
setlocal
if "%PRIME_AGENT_KERNEL_VENV%"=="" set "PRIME_AGENT_KERNEL_VENV=$PipeName"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0prime-agent-gui-host.ps1" -Pipe "%PRIME_AGENT_KERNEL_VENV%" %*
"@
$BridgeCmdContent | Set-Content -LiteralPath $BridgeCmd -Encoding ASCII

# Combined launcher: starts gui-host in background, then launches the desktop client.
$StartCmd = Join-Path $OutputDir "start-prime-agent-desktop.cmd"
$StartCmdContent = @"
@echo off
setlocal
if "%PRIME_AGENT_KERNEL_VENV%"=="" set "PRIME_AGENT_KERNEL_VENV=$PipeName"
start "Prime Agent GUI Host" /min cmd /c ""%~dp0prime-agent-gui-host.cmd""
timeout /t 1 /nobreak >nul
start "" "%~dp0prime-agent-desktop.exe" %*
"@
$StartCmdContent | Set-Content -LiteralPath $StartCmd -Encoding ASCII

# --- 4. Validate bundle contents and version metadata ---
$RequiredFiles = @(
    "prime-agent-desktop.exe",
    "prime-agent-gui-host.cmd",
    "prime-agent-gui-host.ps1",
    "start-prime-agent-desktop.cmd",
    "assets\icon.ico",
    "assets\slash_commands.json",
    "assets\fonts\MapleMono-NF-CN-Regular.ttf",
    "assets\fonts\MapleMono-NF-CN-Bold.ttf",
    "assets\themes\theme-neutral-graphite.json",
    "assets\layouts\presets.json"
)
foreach ($rel in $RequiredFiles) {
    $full = Join-Path $OutputDir $rel
    if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
        throw "Bundle validation failed: missing $rel"
    }
    if ((Get-Item -LiteralPath $full).Length -le 0) {
        throw "Bundle validation failed: $rel is empty"
    }
}

$CargoTomlPath = Join-Path $ProjectRoot "Cargo.toml"
$CargoVersion = $null
foreach ($line in Get-Content -LiteralPath $CargoTomlPath) {
    if ($line -match '^\s*version\s*=\s*"([^"]+)"') {
        $CargoVersion = $Matches[1]
        break
    }
}
if ($CargoVersion -and $CargoVersion -ne $Version) {
    Write-Warning "Cargo.toml package version is $CargoVersion, expected $Version. Update Cargo.toml before tagging."
}

$vi = (Get-Item -LiteralPath $BundleExe).VersionInfo
Write-Host ("Executable      : {0} ({1:N1} MB)" -f $BundleExe, ((Get-Item $BundleExe).Length / 1MB))
Write-Host ("ProductName     : {0}" -f $vi.ProductName)
Write-Host ("FileDescription : {0}" -f $vi.FileDescription)
Write-Host ("OriginalFilename: {0}" -f $vi.OriginalFilename)
Write-Host ("FileVersion     : {0}" -f $vi.FileVersion)
Write-Host ("ProductVersion  : {0}" -f $vi.ProductVersion)
Write-Host ("Bridge mode     : {0}" -f $BridgeMode)

$Sha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $BundleExe).Hash.ToLowerInvariant()
$FileCount = (Get-ChildItem -LiteralPath $OutputDir -Recurse -File).Count
$Manifest = [ordered]@{
    name = "Prime Agent Desktop"
    version = $Version
    target = "x86_64-pc-windows-msvc"
    executable = "prime-agent-desktop.exe"
    sha256 = $Sha256
    toolchain = $Toolchain
    cargoVersion = $CargoVersion
    bridgeMode = $BridgeMode
    pipe = $PipeName
    launchCommand = "start-prime-agent-desktop.cmd"
    stagedFiles = $FileCount
}
$ManifestPath = Join-Path $OutputDir "bundle-manifest.json"
($Manifest | ConvertTo-Json -Depth 4) | Set-Content -LiteralPath $ManifestPath -Encoding UTF8

if (-not $NoZip) {
    $DistDir = Join-Path $ProjectRoot "target\dist"
    New-Item -ItemType Directory -Path $DistDir -Force | Out-Null
    $ZipPath = Join-Path $DistDir "prime-agent-desktop-$Version-win-x64.zip"
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    Compress-Archive -Path (Join-Path $OutputDir "*") -DestinationPath $ZipPath -CompressionLevel Optimal -Force
    Write-Host "Release archive: $ZipPath ($('{0:N1}' -f ((Get-Item $ZipPath).Length / 1MB)) MB)"
}

Write-Host "Bundle ready: $OutputDir"
