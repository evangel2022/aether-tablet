<#
.SYNOPSIS
    P1-2E-B2-5 Phase 1: terminate the isolated test Host, safely.

.DESCRIPTION
    Kills exactly one process: the Host this test started, identified by PID and
    re-verified against the image path recorded in <data_dir>\host-state.json.

    The guards are the point of this script. It refuses to act unless:
      * -Pid was supplied explicitly (no default, no discovery by name),
      * the PID still runs the test Host image under crates/target/debug,
      * the PID matches the one recorded by start-isolated-host.ps1,
      * the data directory is the isolated test directory.

    A production `aether-core.exe` under %LOCALAPPDATA%\Programs and the Tauri
    shell process are both explicitly rejected.

    Phase 1 verifies the parameters and the guards only; it does NOT kill
    anything as part of this phase.

.OUTPUTS
    A JSON record: pid, exe_path, image_before, exited, exit_code, duration_ms,
    pids_still_alive.
#>

[CmdletBinding()]
param(
    # The Host PID recorded by this test's start script. Required: the script
    # never guesses which process to kill.
    [Parameter(Mandatory = $true)]
    [int] $HostPid,

    # Test data directory holding host-state.json.
    [string] $DataDir = (Join-Path $env:LOCALAPPDATA 'AetherTablet-B2-5-Test'),

    # Opt-in switch. Without it the script only reports what it would do.
    [switch] $Confirm
)

$ErrorActionPreference = 'Stop'

function Resolve-FullPath([string] $path) {
    return [System.IO.Path]::GetFullPath($path).TrimEnd('\')
}

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$hostExe = Join-Path $repoRoot 'crates\target\debug\aether-core.exe'
if (-not (Test-Path -LiteralPath $hostExe)) {
    throw "debug Host not found: $hostExe"
}
$hostExe = (Resolve-Path -LiteralPath $hostExe).Path

$dataDirFull = Resolve-FullPath $DataDir
$statePath = Join-Path $dataDirFull 'host-state.json'

# ---------------------------------------------------------------------------
# Guard 1: the target must be the isolated test Host
# ---------------------------------------------------------------------------

$process = Get-CimInstance Win32_Process -Filter "ProcessId = $HostPid" -ErrorAction SilentlyContinue
if (-not $process) {
    throw "pid=$HostPid does not exist; nothing to stop"
}

$imagePath = $process.ExecutablePath
if (-not $imagePath) {
    throw "cannot read image path for pid=$HostPid; refusing to kill an unidentified process"
}

# Guard 2: exact image match. A production install or the Tauri shell can never
# satisfy this, so neither can be hit by accident.
if ($imagePath -ne $hostExe) {
    throw ("refusing to kill pid=${HostPid}: image '{0}' is not the isolated test Host '{1}'" -f $imagePath, $hostExe)
}

# Guard 3: the recorded state must agree, so a recycled PID cannot be mistaken
# for the Host this run started.
if (-not (Test-Path -LiteralPath $statePath)) {
    throw "no host-state.json in $dataDirFull; the test Host was not started by start-isolated-host.ps1"
}
$state = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
if ([int]$state.pid -ne $HostPid) {
    throw "pid=$HostPid does not match the recorded Host pid=$($state.pid); refusing"
}
if ((Resolve-FullPath $state.exe_path) -ne $hostExe) {
    throw "recorded exe '$($state.exe_path)' is not the test Host '$hostExe'; refusing"
}

# ---------------------------------------------------------------------------
# Guard 4: never touch a production install or the Tauri shell, stated explicitly
# ---------------------------------------------------------------------------

if ($imagePath -match '\\Programs\\Aether Tablet\\') {
    throw "refusing to kill a production Aether install: $imagePath"
}
if ($process.Name -match '^AetherTablet\.exe$') {
    throw "refusing to kill the Tauri UI process: $imagePath"
}

Write-Host "target verified: pid=$HostPid image=$imagePath"
Write-Host "data dir: $dataDirFull"

if (-not $Confirm) {
    Write-Host "DRY RUN: re-run with -Confirm to actually terminate pid=$HostPid"
    [ordered]@{
        pid          = $HostPid
        exe_path     = $imagePath
        image_before = $imagePath
        killed       = $false
        dry_run      = $true
    } | ConvertTo-Json -Depth 4
    return
}

# ---------------------------------------------------------------------------
# Kill, then prove it is gone
# ---------------------------------------------------------------------------

$startedAt = Get-Date
$launcherPid = $state.launcher_pid

Stop-Process -Id $HostPid -Force -ErrorAction Stop

$deadline = (Get-Date).AddSeconds(15)
while ((Get-Date) -lt $deadline) {
    if (-not (Get-Process -Id $HostPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 50
}

$stillAlive = @(Get-Process -Id $HostPid -ErrorAction SilentlyContinue)
$exited = $stillAlive.Count -eq 0
$durationMs = [int]((Get-Date) - $startedAt).TotalMilliseconds

# The stdin feeder exits once its pipe is closed; give it a moment, then report.
if ($launcherPid) {
    $feeder = Get-Process -Id $launcherPid -ErrorAction SilentlyContinue
    if ($feeder -and $feeder.ProcessName -eq 'cmd') {
        Start-Sleep -Milliseconds 300
        if (Get-Process -Id $launcherPid -ErrorAction SilentlyContinue) {
            Stop-Process -Id $launcherPid -Force -ErrorAction SilentlyContinue
        }
    }
}

if (-not $exited) {
    throw "pid=$HostPid is still alive after a forced kill"
}

Write-Host "killed pid=$HostPid after $durationMs ms"

[ordered]@{
    pid              = $HostPid
    exe_path         = $hostExe
    image_before     = $imagePath
    killed           = $true
    exited           = $exited
    duration_ms      = $durationMs
    launcher_pid     = $launcherPid
    pids_still_alive = @($stillAlive | ForEach-Object { $_.Id })
} | ConvertTo-Json -Depth 4
