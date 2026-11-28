<#
.SYNOPSIS
    P1-2E-B2-5 Phase 1: start an isolated debug Host for crash/restart testing.

.DESCRIPTION
    Starts `crates/target/debug/aether-core.exe serve` against a dedicated test
    data directory and a dedicated test port, then verifies the process identity
    and the listening socket.

    Why a `cmd | ping` wrapper instead of Start-Process:
    the Host shuts down when its stdin reaches EOF, which is the contract its
    real parent (the Tauri shell) relies on. A plain Start-Process gives the
    child an immediately-closed stdin, so the Host would exit a moment after
    reporting ready. Feeding stdin from `ping -n <count>` keeps the pipe open for
    the Host's whole life without anybody having to hold a handle. Phase 1 never
    closes that pipe deliberately; killing the Host is a separate, later step.

    This script touches nothing outside the test directory. It never starts,
    stops or inspects any other Aether process, and it never deletes the test
    directory.

.OUTPUTS
    A JSON record on stdout describing the started Host, also written to
    <data_dir>\host-state.json so later scripts can find it without re-deriving
    paths: pid, launcher_pid, exe_path, exe_sha256, data_dir, db_path, port,
    state_path, started_at, stdout_log, stderr_log.
#>

[CmdletBinding()]
param(
    # Test data directory. Must not be the production or Preview directory.
    [string] $DataDir = (Join-Path $env:LOCALAPPDATA 'AetherTablet-B2-5-Test'),

    # Test HTTP port. Must be free before start-up.
    [int] $Port = 48990,

    # How long the stdin feeder keeps the pipe open, in ping iterations (~1/s).
    [int] $StdinHoldSeconds = 14400
)

$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------
# Fixed paths
# ---------------------------------------------------------------------------

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if (-not (Test-Path -LiteralPath $repoRoot)) {
    throw "cannot resolve repository root from $PSScriptRoot"
}

$hostExe = Join-Path $repoRoot 'crates\target\debug\aether-core.exe'
if (-not (Test-Path -LiteralPath $hostExe)) {
    throw "debug Host not found: $hostExe (Phase 0 established this is the only build with migrations 0006/0007)"
}
$hostExe = (Resolve-Path -LiteralPath $hostExe).Path

# ---------------------------------------------------------------------------
# Isolation guards
# ---------------------------------------------------------------------------

function Resolve-FullPath([string] $path) {
    return [System.IO.Path]::GetFullPath($path).TrimEnd('\')
}

$dataDirFull = Resolve-FullPath $DataDir

$forbidden = @(
    (Resolve-FullPath (Join-Path $env:LOCALAPPDATA 'Aether Tablet Preview')),
    (Resolve-FullPath (Join-Path $env:LOCALAPPDATA 'AetherOS\Core')),
    (Resolve-FullPath (Join-Path $env:LOCALAPPDATA 'AetherOS'))
)

foreach ($bad in $forbidden) {
    if ($dataDirFull -eq $bad -or $dataDirFull.StartsWith($bad + '\')) {
        throw "refusing to use a real Aether data directory: $dataDirFull"
    }
}

if ($dataDirFull -eq (Resolve-FullPath $repoRoot)) {
    throw "refusing to use the repository root as the test data directory"
}

# ---------------------------------------------------------------------------
# Port must be free before we claim it
# ---------------------------------------------------------------------------

$listeners = @(Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction SilentlyContinue)
if ($listeners.Count -gt 0) {
    throw "test port $Port is already in use (pid=$($listeners[0].OwningProcess)); pick another with -Port"
}

# ---------------------------------------------------------------------------
# Refuse to start a second test Host against the same directory
# ---------------------------------------------------------------------------

$statePath = Join-Path $dataDirFull 'host-state.json'
if (Test-Path -LiteralPath $statePath) {
    $previous = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
    if ($previous.pid) {
        $existing = Get-Process -Id $previous.pid -ErrorAction SilentlyContinue
        if ($existing -and $existing.Path -eq $hostExe) {
            throw "an isolated test Host is already running (pid=$($previous.pid)); stop it first with kill-host.ps1"
        }
    }
}

# ---------------------------------------------------------------------------
# Prepare the test data directory (never deleted by this script)
# ---------------------------------------------------------------------------

if (-not (Test-Path -LiteralPath $dataDirFull)) {
    New-Item -ItemType Directory -Force -Path $dataDirFull | Out-Null
}

$dbPath = Join-Path $dataDirFull 'state.sqlite3'
$stdoutLog = Join-Path $dataDirFull 'host.stdout.log'
$stderrLog = Join-Path $dataDirFull 'host.stderr.log'

# Fresh logs per run; the database is deliberately left in place so a restart
# can be tested against the same file.
Remove-Item -LiteralPath $stdoutLog -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $stderrLog -ErrorAction SilentlyContinue

# ---------------------------------------------------------------------------
# Launch through cmd with a stdin feeder that never reaches EOF
# ---------------------------------------------------------------------------

$launcherCommand = 'ping -n {0} 127.0.0.1 | "{1}" serve' -f $StdinHoldSeconds, $hostExe

$env:AETHER_DATA_DIR = $dataDirFull
$env:AETHER_HTTP_PORT = "$Port"

$startedAt = (Get-Date).ToString('o')

$launcher = Start-Process -FilePath 'cmd.exe' `
    -ArgumentList '/c', $launcherCommand `
    -WorkingDirectory $dataDirFull `
    -RedirectStandardOutput $stdoutLog `
    -RedirectStandardError $stderrLog `
    -WindowStyle Hidden `
    -PassThru

Write-Host "launcher pid=$($launcher.Id)"

# ---------------------------------------------------------------------------
# Wait for readiness, then verify identity from the Host's own stdout
# ---------------------------------------------------------------------------

$deadline = (Get-Date).AddSeconds(30)
$reportedPid = $null
$reportedListen = $null

while ((Get-Date) -lt $deadline) {
    if (Test-Path -LiteralPath $stdoutLog) {
        $text = Get-Content -LiteralPath $stdoutLog -Raw -ErrorAction SilentlyContinue
        if ($text) {
            foreach ($line in ($text -split "`r?`n")) {
                if ($line -match '^running_pid=(\d+)$') { $reportedPid = [int]$Matches[1] }
                if ($line -match '^http_listen=(.+)$') { $reportedListen = $Matches[1].Trim() }
            }
        }
    }
    if ($reportedPid -and $reportedListen) { break }
    if ($launcher.HasExited) { break }
    Start-Sleep -Milliseconds 100
}

if (-not $reportedPid) {
    $out = if (Test-Path -LiteralPath $stdoutLog) { Get-Content -LiteralPath $stdoutLog -Raw } else { '' }
    $err = if (Test-Path -LiteralPath $stderrLog) { Get-Content -LiteralPath $stderrLog -Raw } else { '' }
    throw "Host never reported running_pid within 30 s`nstdout:`n$out`nstderr:`n$err"
}

# ---------------------------------------------------------------------------
# Verify the image path and that the Host is a child of our launcher
# ---------------------------------------------------------------------------

$hostProcess = Get-CimInstance Win32_Process -Filter "ProcessId = $reportedPid" -ErrorAction SilentlyContinue
if (-not $hostProcess) {
    throw "pid=$reportedPid reported by the Host does not exist"
}
$imagePath = $hostProcess.ExecutablePath
if ($imagePath -ne $hostExe) {
    throw "pid=$reportedPid runs '$imagePath', expected '$hostExe'"
}
if ($hostProcess.ParentProcessId -ne $launcher.Id) {
    throw "pid=$reportedPid parent is $($hostProcess.ParentProcessId), expected our launcher $($launcher.Id)"
}

# ---------------------------------------------------------------------------
# Verify the listening socket belongs to that exact process
# ---------------------------------------------------------------------------

$listeners = @(Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction SilentlyContinue)
if ($listeners.Count -eq 0) {
    throw "Host reported ready but nothing is listening on port $Port"
}
if ($listeners[0].OwningProcess -ne $reportedPid) {
    throw "port $Port is owned by pid=$($listeners[0].OwningProcess), not the Host pid=$reportedPid"
}

$sha = (Get-FileHash -LiteralPath $hostExe -Algorithm SHA256).Hash

# ---------------------------------------------------------------------------
# Record
# ---------------------------------------------------------------------------

$record = [ordered]@{
    pid          = $reportedPid
    launcher_pid = $launcher.Id
    exe_path     = $hostExe
    exe_sha256   = $sha
    data_dir     = $dataDirFull
    db_path      = $dbPath
    port         = $Port
    listen       = $reportedListen
    state_path   = $statePath
    started_at   = $startedAt
    stdout_log   = $stdoutLog
    stderr_log   = $stderrLog
}

[System.IO.File]::WriteAllText($statePath, ($record | ConvertTo-Json -Depth 4), (New-Object System.Text.UTF8Encoding($false)))

Write-Host "host ready: pid=$reportedPid launcher=$($launcher.Id) port=$Port"
Write-Host "data=$dataDirFull"
Write-Host "db=$dbPath"
Write-Host "sha256=$sha"

$record | ConvertTo-Json -Depth 4
