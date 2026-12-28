#Requires -Version 5.1
<#
.SYNOPSIS
  Shared pre-install, process-close, backup, rollback, and verification helper for
  Prime Agent Desktop NSIS setup and external updater scripts.

.SAFETY RULES
  - Never touches python.exe processes.
  - Never touches processes under .prime\agent, kernel-venv, or .local\share\prime-agent-node.
  - Never touches the helper's own process or any of its ancestors.
  - Only matches node.exe whose executable is inside -InstallDir, whose command line
    references a script or file path inside -InstallDir (such as
    prime-agent-gui-host.mjs or runtime\dist\...\cli.js). It never matches
    processes running from dev trees, host daemons, or other install folders.
  - Use -DryRun to preview matches without closing or terminating anything.

.EXAMPLES
  powershell -NoProfile -ExecutionPolicy Bypass -File installer-helper.ps1 -Action CloseProcesses -InstallDir "C:\Apps\Prime" -DryRun
  powershell -NoProfile -ExecutionPolicy Bypass -File installer-helper.ps1 -Action ValidatePath -InstallDir "D:\Apps\Prime"
  powershell -NoProfile -ExecutionPolicy Bypass -File installer-helper.ps1 -Action Backup -InstallDir "C:\Apps\Prime" -BackupDir "$env:TEMP\PrimeAgentDesktop-Backup-1.2.3"
  powershell -NoProfile -ExecutionPolicy Bypass -File installer-helper.ps1 -Action Rollback -InstallDir "C:\Apps\Prime" -BackupDir "$env:TEMP\PrimeAgentDesktop-Backup-1.2.3"
  powershell -NoProfile -ExecutionPolicy Bypass -File installer-helper.ps1 -Action VerifyInstall -InstallDir "C:\Apps\Prime" -ExpectedVersion "0.9.8-desktop-3"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('ValidatePath', 'CloseProcesses', 'Backup', 'Rollback', 'VerifyInstall')]
    [string]$Action,

    [Parameter(Mandatory = $true)]
    [string]$InstallDir,

    [string]$BackupDir = '',
    [string]$ExpectedVersion = '',
    [int]$TimeoutSeconds = 5,
    [switch]$AllowNonEmptyForeign,
    [switch]$DryRun
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

$script:AppCriticalFiles = @(
    'prime-agent-desktop.exe',
    'prime-agent-gui-host.mjs',
    'prime-agent-gui-host.cmd',
    'bundle-manifest.json',
    'Prime Agent Desktop.vbs',
    'start-prime-agent-desktop.cmd'
)

function Write-Info([string]$Message) {
    Write-Output $Message
}

function Normalize-DirectoryPath {
    param([string]$RawPath)

    if ([string]::IsNullOrWhiteSpace($RawPath)) {
        throw "Path is empty."
    }
    $p = $RawPath.Trim().Trim('"').Trim("'")
    if ([string]::IsNullOrWhiteSpace($p)) {
        throw "Path is empty after trimming quotes."
    }
    # Must be an absolute local drive-letter path (e.g. C:\... or C:\)
    if ($p -notmatch '^[A-Za-z]:\\') {
        throw "Path must be an absolute local drive path (for example C:\Apps\PrimeAgent), not a relative path or UNC share: $p"
    }
    # Reject invalid Win32 path characters in the path portion (after 'C:\')
    $tail = $p.Substring(3)
    if ($tail.IndexOfAny([char[]]@('<', '>', '"', '|', '?', '*')) -ge 0) {
        throw "Path contains invalid characters: $p"
    }
    $full = [System.IO.Path]::GetFullPath($p)
    # Strip trailing backslashes except root 'C:\'
    if ($full.Length -gt 3) {
        $full = $full.TrimEnd('\')
    }
    return $full
}

function Get-NormalizedForbiddenRoots {
    $roots = New-Object System.Collections.Generic.List[string]
    foreach ($candidate in @(
        $env:WINDIR,
        $env:SystemRoot,
        $env:ProgramFiles,
        ${env:ProgramFiles(x86)},
        $env:CommonProgramFiles,
        ${env:CommonProgramFiles(x86)},
        $env:ProgramData,
        $env:USERPROFILE,
        $env:APPDATA,
        $env:LOCALAPPDATA,
        [Environment]::GetFolderPath('Desktop'),
        [Environment]::GetFolderPath('CommonDesktopDirectory'),
        [Environment]::GetFolderPath('MyDocuments'),
        (Join-Path $env:USERPROFILE 'Desktop'),
        (Join-Path $env:USERPROFILE 'OneDrive'),
        (Join-Path $env:USERPROFILE 'Downloads')
    )) {
        if ($candidate) {
            try {
                $r = [System.IO.Path]::GetFullPath($candidate).TrimEnd('\')
                if (-not ($roots -icontains $r)) {
                    $roots.Add($r)
                }
            } catch { }
        }
    }
    return $roots
}

function Test-PathSafety {
    param([string]$FullPath)

    # 1. Drive root like C:\ or C:
    if ($FullPath -match '^[A-Za-z]:\\?$') {
        return @{ Safe = $false; Reason = "Drive root directories ($FullPath) cannot be used as the installation folder."; Code = 10 }
    }
    # 2. Length guard: bundled runtime has deep node_modules paths (max relative path ~161 chars)
    if ($FullPath.Length -gt 100) {
        return @{ Safe = $false; Reason = "Install path is too long ($($FullPath.Length) chars). Please choose a shorter path under 100 characters (for example D:\Apps\Prime Agent Desktop)."; Code = 11 }
    }
    # 3. System directories and special folders (exact root or subdirectories of Windows)
    $winDir = [System.IO.Path]::GetFullPath($env:WINDIR).TrimEnd('\')
    if ($FullPath.Equals($winDir, [StringComparison]::OrdinalIgnoreCase) -or
        $FullPath.StartsWith($winDir + '\', [StringComparison]::OrdinalIgnoreCase)) {
        return @{ Safe = $false; Reason = "The Windows directory ($winDir) and its subfolders are protected."; Code = 10 }
    }
    $forbidden = Get-NormalizedForbiddenRoots
    foreach ($f in $forbidden) {
        if ($FullPath.Equals($f, [StringComparison]::OrdinalIgnoreCase)) {
            return @{ Safe = $false; Reason = "The folder '$FullPath' is a system or user shell root folder. Please choose a subfolder such as '$f\Prime Agent Desktop'."; Code = 10 }
        }
    }
    return @{ Safe = $true; Reason = ''; Code = 0 }
}

function Invoke-ValidatePath {
    try {
        $full = Normalize-DirectoryPath -RawPath $InstallDir
    } catch {
        Write-Info ("INVALID_PATH: " + $_.Exception.Message)
        exit 11
    }

    $safety = Test-PathSafety -FullPath $full
    if (-not $safety.Safe) {
        Write-Info ("UNSAFE_PATH: " + $safety.Reason)
        exit $safety.Code
    }

    $isExistingApp = $false
    if (Test-Path -LiteralPath $full -PathType Container) {
        if ((Test-Path -LiteralPath (Join-Path $full 'bundle-manifest.json') -PathType Leaf) -or
            (Test-Path -LiteralPath (Join-Path $full 'prime-agent-desktop.exe') -PathType Leaf)) {
            $isExistingApp = $true
        }
        $firstItem = Get-ChildItem -LiteralPath $full -Force -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($firstItem -and -not $isExistingApp -and -not $AllowNonEmptyForeign) {
            Write-Info "NONEMPTY_FOREIGN: '$full' is not empty and does not contain Prime Agent Desktop files. Please pick an empty folder or a subfolder named 'Prime Agent Desktop' to avoid mixing files."
            exit 12
        }
        if ($firstItem -and -not $isExistingApp -and $AllowNonEmptyForeign) {
            Write-Info "OK:NONEMPTY_CONFIRMED:$full"
            exit 0
        }
        if ($isExistingApp) {
            Write-Info "OK:EXISTING_APP:$full"
            exit 0
        }
        Write-Info "OK:EMPTY_DIR:$full"
        exit 0
    }

    Write-Info "OK:NEW_DIR:$full"
    exit 0
}

function Get-ProtectedProcessIds {
    # Own PID plus all ancestors so the installer shell / launcher is never touched.
    $all = @{}
    try {
        foreach ($p in (Get-CimInstance Win32_Process -ErrorAction Stop)) {
            $all[[int]$p.ProcessId] = [int]$p.ParentProcessId
        }
    } catch { }

    $protected = New-Object 'System.Collections.Generic.HashSet[int]'
    $cur = [int]$PID
    for ($i = 0; $i -lt 16 -and $cur -gt 0; $i++) {
        [void]$protected.Add($cur)
        if ($all.ContainsKey($cur)) {
            $next = $all[$cur]
            if ($next -eq $cur) { break }
            $cur = $next
        } else {
            break
        }
    }
    return $protected
}

function Test-NeverTouchPath {
    param([string]$PathText)
    if ([string]::IsNullOrWhiteSpace($PathText)) { return $false }
    $l = $PathText.ToLowerInvariant()
    # Global host agent home, global kernel-venv, CLI node host runtime
    if ($l.Contains('\.prime\agent') -or
        $l.Contains('kernel-venv') -or
        $l.Contains('\.local\share\prime-agent-node')) {
        return $true
    }
    return $false
}

function Get-InstallDirProcessMatches {
    param([string]$FullDir)

    $dirWithSlash = $FullDir.TrimEnd('\') + '\'
    $dirLower = $dirWithSlash.ToLowerInvariant()
    $protectedIds = Get-ProtectedProcessIds

    $matches = New-Object System.Collections.Generic.List[object]
    $procs = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue)

    foreach ($p in $procs) {
        $procId = [int]$p.ProcessId
        if ($protectedIds.Contains($procId)) { continue }

        $name = if ($p.Name) { [string]$p.Name } else { '' }
        $exe = if ($p.ExecutablePath) { [string]$p.ExecutablePath } else { '' }
        $cmd = if ($p.CommandLine) { [string]$p.CommandLine } else { '' }

        # Never touch python processes at all
        if ($name -ieq 'python.exe' -or $name -ieq 'pythonw.exe' -or $name -ieq 'pwsh.exe' -or $name -ieq 'powershell.exe') { continue }

        # Never touch processes whose binary is in protected host/venv locations
        if (Test-NeverTouchPath $exe) { continue }

        $reason = $null

        if ($name -ieq 'prime-agent-desktop.exe') {
            if ($exe -and $exe.ToLowerInvariant().StartsWith($dirLower)) {
                $reason = 'app-exe-in-dir'
            } elseif ($cmd) {
                $cmdNorm = $cmd.Replace('/', '\').ToLowerInvariant()
                if ($cmdNorm.Contains($dirLower)) { $reason = 'app-exe-cmdline-in-dir' }
            }
        } elseif ($name -ieq 'node.exe') {
            $cmdNorm = $cmd.Replace('/', '\').ToLowerInvariant()
            $exeInside = ($exe -and $exe.ToLowerInvariant().StartsWith($dirLower))
            $cmdInside = ($cmd -and $cmdNorm.Contains($dirLower))

            # Extra guard: even if command line somehow mentions install dir inside protected paths, skip
            if ($cmd -and (Test-NeverTouchPath $cmd)) {
                # Only skip when the executable itself is a host path OR the matched script is host daemon script.
                # Specifically protect host daemon cli-node.js under .local\share\prime-agent-node and .prime\agent
                if ($cmdNorm.Contains('\.local\share\prime-agent-node') -or $cmdNorm.Contains('\.prime\agent')) {
                    continue
                }
            }

            if ($exeInside) {
                $reason = 'node-exe-in-dir'
            } elseif ($cmdInside) {
                $reason = 'node-cmdline-in-dir'
            }
        }

        if ($reason) {
            $matches.Add([pscustomobject]@{
                ProcessId      = $procId
                Name           = $name
                ExecutablePath = $exe
                Reason         = $reason
                CommandLine    = $cmd
            })
        }
    }
    return $matches
}

function Invoke-CloseProcesses {
    try {
        $full = Normalize-DirectoryPath -RawPath $InstallDir
    } catch {
        Write-Info ("INVALID_PATH: " + $_.Exception.Message)
        exit 11
    }
    $safety = Test-PathSafety -FullPath $full
    if (-not $safety.Safe) {
        Write-Info ("UNSAFE_PATH: " + $safety.Reason)
        exit $safety.Code
    }

    $found = @(Get-InstallDirProcessMatches -FullDir $full)
    if ($DryRun) {
        Write-Info "DRYRUN: $($found.Count) matching process(es) for install dir '$full' (nothing will be closed or killed)."
        foreach ($m in $found) {
            Write-Info ("DRYRUN_MATCH: PID={0} Name={1} Reason={2} Exe={3} Cmd={4}" -f $m.ProcessId, $m.Name, $m.Reason, $m.ExecutablePath, $m.CommandLine)
        }
        # Also print explicit sample of protected/host processes for audit visibility
        $hostCount = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object {
            $_.CommandLine -and $_.CommandLine.Contains('prime-agent-daemon') -and -not $_.CommandLine.Contains('prime-agent-desktop-daemon')
        }).Count
        Write-Info "DRYRUN_HOST_DAEMON_PROCESSES_UNTOUCHED: $hostCount"
        exit 0
    }

    if ($found.Count -eq 0) {
        Write-Info "No running Prime Agent Desktop processes found for '$full'."
        exit 0
    }

    Write-Info "Requesting graceful close for $($found.Count) process(es)..."
    foreach ($m in $found) {
        try {
            $proc = Get-Process -Id $m.ProcessId -ErrorAction SilentlyContinue
            if ($proc) {
                # CloseMainWindow sends WM_CLOSE without force-killing or touching child trees.
                $closed = $proc.CloseMainWindow()
                Write-Info ("CloseMainWindow PID={0} ({1}): {2}" -f $m.ProcessId, $m.Name, $closed)
            }
        } catch {
            Write-Info ("CloseMainWindow skipped for PID=$($m.ProcessId): " + $_.Exception.Message)
        }
    }

    $deadline = (Get-Date).AddSeconds([Math]::Max(0, $TimeoutSeconds))
    while ((Get-Date) -lt $deadline) {
        $still = @($found | Where-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue })
        if ($still.Count -eq 0) { break }
        Start-Sleep -Milliseconds 200
    }

    $remaining = @(Get-InstallDirProcessMatches -FullDir $full)
    $stillCount = 0
    foreach ($m in $remaining) {
        # Force-terminate only PIDs that STILL match our strict directory rules
        try {
            Stop-Process -Id $m.ProcessId -Force -ErrorAction Stop
            Write-Info ("Force-stopped remaining target process PID={0} ({1})" -f $m.ProcessId, $m.Name)
        } catch {
            $stillCount++
            Write-Info ("Could not stop PID=$($m.ProcessId): " + $_.Exception.Message)
        }
    }
    Start-Sleep -Milliseconds 300
    $final = @(Get-InstallDirProcessMatches -FullDir $full)
    Write-Info "Remaining target processes after close: $($final.Count)"
    if ($final.Count -gt 0) {
        exit 20
    }
    exit 0
}

function Get-PreExistingTopLevelEntries {
    param([string]$Dir)
    if (-not (Test-Path -LiteralPath $Dir -PathType Container)) { return @() }
    return @(Get-ChildItem -LiteralPath $Dir -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
}

function Invoke-Backup {
    try {
        $full = Normalize-DirectoryPath -RawPath $InstallDir
    } catch {
        Write-Info ("INVALID_PATH: " + $_.Exception.Message)
        exit 11
    }
    $safety = Test-PathSafety -FullPath $full
    if (-not $safety.Safe) {
        Write-Info ("UNSAFE_PATH: " + $safety.Reason)
        exit $safety.Code
    }

    if (-not $BackupDir) {
        $stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')
        $BackupDir = Join-Path $env:TEMP "PrimeAgentDesktop-Backup-$stamp"
    }
    # Never allow backup directory inside the install directory (would be recursively wiped or mixed)
    if ($BackupDir.ToLowerInvariant().StartsWith(($full.TrimEnd('\') + '\').ToLowerInvariant())) {
        Write-Info "INVALID_BACKUP_DIR: BackupDir must not be inside InstallDir."
        exit 13
    }

    $hasExistingExe = Test-Path -LiteralPath (Join-Path $full 'prime-agent-desktop.exe') -PathType Leaf
    $preEntries = @(Get-PreExistingTopLevelEntries -Dir $full)
    $previousVersion = ''
    $manifestPath = Join-Path $full 'bundle-manifest.json'
    if (Test-Path -LiteralPath $manifestPath -PathType Leaf) {
        try {
            $m = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
            if ($m.version) { $previousVersion = [string]$m.version }
        } catch { }
    }

    if ($DryRun) {
        Write-Info "DRYRUN: Backup hadExistingInstall=$hasExistingExe previousVersion=$previousVersion backupDir=$BackupDir preExistingEntries=$($preEntries.Count)"
        exit 0
    }

    New-Item -ItemType Directory -Path $BackupDir -Force | Out-Null
    $filesBackup = New-Object System.Collections.Generic.List[string]
    if ($hasExistingExe) {
        $backupFilesDir = Join-Path $BackupDir 'files'
        New-Item -ItemType Directory -Path $backupFilesDir -Force | Out-Null
        foreach ($rel in $script:AppCriticalFiles) {
            $src = Join-Path $full $rel
            if (Test-Path -LiteralPath $src -PathType Leaf) {
                Copy-Item -LiteralPath $src -Destination (Join-Path $backupFilesDir $rel) -Force
                $filesBackup.Add($rel)
            }
        }
        # Also preserve runtime/dist/bundle/cli.js and assets/icon.ico (key runtime files that break startup if half-written)
        foreach ($extraRel in @('runtime\dist\bundle\cli.js', 'runtime\dist\cli.js', 'assets\icon.ico')) {
            $src = Join-Path $full $extraRel
            if (Test-Path -LiteralPath $src -PathType Leaf) {
                $dst = Join-Path $backupFilesDir $extraRel
                $dstParent = Split-Path -Parent $dst
                if (-not (Test-Path -LiteralPath $dstParent)) { New-Item -ItemType Directory -Path $dstParent -Force | Out-Null }
                Copy-Item -LiteralPath $src -Destination $dst -Force
                $filesBackup.Add($extraRel)
            }
        }
        Write-Info "Backed up $($filesBackup.Count) existing files to $backupFilesDir"
    }

    $info = [ordered]@{
        installDir             = $full
        hadExistingInstall     = [bool]$hasExistingExe
        previousVersion        = $previousVersion
        backedUpFiles          = @($filesBackup)
        preExistingTopEntries  = $preEntries
        createdAt              = (Get-Date).ToUniversalTime().ToString('o')
    }
    $infoPath = Join-Path $BackupDir 'backup-info.json'
    ($info | ConvertTo-Json -Depth 4) | Set-Content -LiteralPath $infoPath -Encoding UTF8
    Write-Info "OK:BACKUP:$BackupDir"
    exit 0
}

function Copy-FileWithRetry {
    param([string]$Source, [string]$Destination, [int]$MaxRetries = 6)
    $parent = Split-Path -Parent $Destination
    if (-not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    for ($i = 1; $i -le $MaxRetries; $i++) {
        try {
            Copy-Item -LiteralPath $Source -Destination $Destination -Force -ErrorAction Stop
            return $true
        } catch {
            if ($i -eq $MaxRetries) {
                Write-Info ("Copy failed after $MaxRetries attempts ($Source -> $Destination): " + $_.Exception.Message)
                return $false
            }
            Start-Sleep -Milliseconds 400
        }
    }
    return $false
}

function Invoke-Rollback {
    try {
        $full = Normalize-DirectoryPath -RawPath $InstallDir
    } catch {
        Write-Info ("INVALID_PATH: " + $_.Exception.Message)
        exit 11
    }
    $safety = Test-PathSafety -FullPath $full
    if (-not $safety.Safe) {
        Write-Info ("UNSAFE_PATH: " + $safety.Reason)
        exit $safety.Code
    }

    $info = $null
    $infoPath = if ($BackupDir) { Join-Path $BackupDir 'backup-info.json' } else { '' }
    if ($infoPath -and (Test-Path -LiteralPath $infoPath -PathType Leaf)) {
        try { $info = Get-Content -LiteralPath $infoPath -Raw | ConvertFrom-Json } catch { }
    }

    if (-not $info) {
        Write-Info "No valid backup manifest found at '$infoPath'; nothing to roll back (existing install untouched by backup)."
        exit 0
    }

    # Extra guard: backup manifest's installDir must match the requested InstallDir
    if ($info.installDir -and ([string]$info.installDir).TrimEnd('\') -ne $full.TrimEnd('\')) {
        Write-Info "BACKUP_DIR_MISMATCH: Refusing rollback into unexpected directory '$full'."
        exit 14
    }

    if ($DryRun) {
        Write-Info ("DRYRUN: Rollback would restore existing={0}, previousVersion={1} into {2}" -f $info.hadExistingInstall, $info.previousVersion, $full)
        exit 0
    }

    New-Item -ItemType Directory -Path $full -Force | Out-Null
    $ok = $true

    if ($info.hadExistingInstall) {
        # Restore backed-up critical files with sharing-violation retry
        $filesDir = Join-Path $BackupDir 'files'
        if (Test-Path -LiteralPath $filesDir -PathType Container) {
            foreach ($rel in @($info.backedUpFiles)) {
                $src = Join-Path $filesDir ([string]$rel)
                $dst = Join-Path $full ([string]$rel)
                if (Test-Path -LiteralPath $src -PathType Leaf) {
                    if (-not (Copy-FileWithRetry -Source $src -Destination $dst)) {
                        $ok = $false
                    }
                }
            }
        }
    } else {
        # Fresh install failed: remove ONLY top-level payload entries that were NOT present before backup
        $pre = @{}
        foreach ($e in @($info.preExistingTopEntries)) { $pre[[string]$e.ToLowerInvariant()] = $true }
        $payloadNames = @(
            'assets', 'node_modules', 'runtime',
            'prime-agent-desktop.exe', 'prime-agent-gui-host.mjs', 'prime-agent-gui-host.cmd',
            'bundle-manifest.json', 'Prime Agent Desktop.vbs', 'start-prime-agent-desktop.cmd', 'uninstall.exe'
        )
        foreach ($name in $payloadNames) {
            if (-not $pre.ContainsKey($name.ToLowerInvariant())) {
                $target = Join-Path $full $name
                if (Test-Path -LiteralPath $target) {
                    try {
                        Remove-Item -LiteralPath $target -Recurse -Force -ErrorAction SilentlyContinue
                    } catch { }
                }
            }
        }
        # Remove folder itself if now empty
        $remaining = @(Get-ChildItem -LiteralPath $full -Force -ErrorAction SilentlyContinue)
        if ($remaining.Count -eq 0) {
            Remove-Item -LiteralPath $full -Force -ErrorAction SilentlyContinue
        }
    }

    if ($ok) {
        Write-Info "OK:ROLLBACK_COMPLETE"
        exit 0
    }
    Write-Info "ROLLBACK_PARTIAL_FAILURE: some files could not be restored"
    exit 21
}

function Invoke-VerifyInstall {
    try {
        $full = Normalize-DirectoryPath -RawPath $InstallDir
    } catch {
        Write-Info ("INVALID_PATH: " + $_.Exception.Message)
        exit 11
    }
    $safety = Test-PathSafety -FullPath $full
    if (-not $safety.Safe) {
        Write-Info ("UNSAFE_PATH: " + $safety.Reason)
        exit $safety.Code
    }

    foreach ($req in @('prime-agent-desktop.exe', 'prime-agent-gui-host.mjs', 'bundle-manifest.json')) {
        $p = Join-Path $full $req
        if (-not (Test-Path -LiteralPath $p -PathType Leaf)) {
            Write-Info "VERIFY_FAILED: missing $req"
            exit 30
        }
        $item = Get-Item -LiteralPath $p
        if ($item.Length -le 0) {
            Write-Info "VERIFY_FAILED: zero-byte file $req"
            exit 31
        }
    }

    # Verify runtime dist exists (gui-host imports from runtime/dist)
    if (-not (Test-Path -LiteralPath (Join-Path $full 'runtime\dist') -PathType Container)) {
        Write-Info "VERIFY_FAILED: missing runtime\dist"
        exit 32
    }

    $manifestPath = Join-Path $full 'bundle-manifest.json'
    try {
        $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
        if ($ExpectedVersion -and ([string]$manifest.version -ne $ExpectedVersion)) {
            Write-Info ("VERIFY_FAILED: bundle-manifest version '{0}' does not match expected '{1}' (extraction may have failed)" -f $manifest.version, $ExpectedVersion)
            exit 33
        }
    } catch {
        Write-Info ("VERIFY_FAILED: unreadable bundle-manifest.json: " + $_.Exception.Message)
        exit 34
    }

    Write-Info "OK:VERIFIED version=$ExpectedVersion"
    exit 0
}

switch ($Action) {
    'ValidatePath'   { Invoke-ValidatePath }
    'CloseProcesses' { Invoke-CloseProcesses }
    'Backup'         { Invoke-Backup }
    'Rollback'       { Invoke-Rollback }
    'VerifyInstall'  { Invoke-VerifyInstall }
}
