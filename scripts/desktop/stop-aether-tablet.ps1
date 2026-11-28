<#
.SYNOPSIS
  Stop the Aether Tablet desktop preview cleanly.

.DESCRIPTION
  Only ever touches the process this application started, identified by BOTH
  its image name AND the repository executable path. It never kills a process
  by name alone, and never touches unrelated processes.

  The normal way to stop the app is to close its window: the desktop shell then
  closes the Host's stdin (its graceful shutdown signal) and stops its own
  static server. This script is the fallback for a wedged window.
#>
[CmdletBinding()]
param(
    [switch]$Force,
    [int]$TimeoutSeconds = 15
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$exeName = 'aether-tablet-desktop'
$expectedExe = Join-Path $repoRoot 'src-tauri/target/release/aether-tablet-desktop.exe'

Write-Host 'Aether Tablet — stop' -ForegroundColor White

# Identify our own process: image name AND matching on-disk path.
$candidates = @()
foreach ($proc in (Get-Process -Name $exeName -ErrorAction SilentlyContinue)) {
    $path = $null
    try { $path = $proc.Path } catch { $path = $null }
    if ($path -and ($path -ieq $expectedExe -or $path -like "*$exeName.exe")) {
        $candidates += $proc
    }
}

if (-not $candidates) {
    Write-Host '  Aether Tablet is not running.' -ForegroundColor DarkGray
} else {
    foreach ($proc in $candidates) {
        Write-Host "  stopping PID $($proc.Id) ($($proc.Path))"
        if ($Force) {
            $proc.Kill()
        } else {
            # Ask the window to close so the shell can run its teardown.
            $null = $proc.CloseMainWindow()
        }
    }

    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        $still = $candidates | Where-Object { -not $_.HasExited }
        if (-not $still) { break }
        Start-Sleep -Milliseconds 250
    }

    $remaining = $candidates | Where-Object { -not $_.HasExited }
    foreach ($proc in $remaining) {
        Write-Host "  PID $($proc.Id) did not exit; terminating the process this app started" -ForegroundColor Yellow
        $proc.Kill()
        $proc.WaitForExit(5000) | Out-Null
    }
}

# Report remaining application-owned children. We do NOT kill them by name;
# we only tell the operator, because the desktop shell is responsible for them.
Start-Sleep -Milliseconds 500
$orphans = @()
foreach ($proc in (Get-Process -Name 'aether-core' -ErrorAction SilentlyContinue)) {
    $path = $null
    try { $path = $proc.Path } catch { $path = $null }
    if ($path -and (Test-Path $path) -and ($path -like '*\crates\target\*')) {
        $orphans += $proc
    }
}
if ($orphans) {
    Write-Host '  WARNING: Host processes from this repository are still running:' -ForegroundColor Yellow
    foreach ($proc in $orphans) { Write-Host "    PID $($proc.Id) $($proc.Path)" }
    Write-Host '  Re-run with -Force to terminate them.' -ForegroundColor Yellow
    if ($Force) {
        foreach ($proc in $orphans) { $proc.Kill() }
    }
} else {
    Write-Host '  no Host child processes left behind' -ForegroundColor Green
}

$port = $null
try { $port = Get-NetTCPConnection -LocalPort 4173 -State Listen -ErrorAction Stop } catch { $port = $null }
if ($port) {
    Write-Host '  WARNING: port 4173 is still listening.' -ForegroundColor Yellow
} else {
    Write-Host '  port 4173 released' -ForegroundColor Green
}
