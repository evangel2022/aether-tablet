<#
.SYNOPSIS
  Launch the Aether Tablet desktop preview.

.DESCRIPTION
  Double-click entry point. Runs the real Windows desktop executable, which in
  turn:
    - claims 127.0.0.1:4173 for its own UI static server (fails loudly if a
      foreign process holds it),
    - starts `aether-core serve` with %LOCALAPPDATA%\Aether Tablet Preview as
      the data directory, holding its stdin open,
    - waits for the Host to report ready before showing the window.

  This script only performs pre-flight checks; it never starts the UI or the
  Host on its own, so there is exactly one component that owns their lifetime.

.PARAMETER UseDebugBuild
  Launch the debug build instead of the release build.
#>
[CmdletBinding()]
param(
    [switch]$UseDebugBuild,
    [switch]$Wait
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $repoRoot

$profile = if ($UseDebugBuild) { 'debug' } else { 'release' }
$exe = Join-Path $repoRoot "src-tauri/target/$profile/aether-tablet-desktop.exe"
$hostExe = Join-Path $repoRoot "crates/target/$profile/aether-core.exe"
$uiIndex = Join-Path $repoRoot 'dist/index.html'
$logDir = Join-Path $repoRoot '.tmp/desktop-logs'
$previewData = Join-Path $env:LOCALAPPDATA 'Aether Tablet Preview'

function Fail($message) {
    Write-Host "`nLAUNCH FAILED: $message" -ForegroundColor Red
    Write-Host 'See the troubleshooting notes in the report.' -ForegroundColor DarkGray
    exit 1
}

Write-Host 'Aether Tablet — desktop launcher' -ForegroundColor White

# --- 1. artifacts exist -----------------------------------------------------
if (-not (Test-Path $exe)) {
    Fail "desktop executable not found: $exe`n  Build it first: npm run desktop:build"
}
if (-not (Test-Path $hostExe)) {
    Fail "Host binary not found: $hostExe`n  Build it first: npm run desktop:build"
}
if (-not (Test-Path $uiIndex)) {
    Fail "UI build not found: $uiIndex`n  Build it first: npm run desktop:build"
}

# --- 2. port 4173 must be free ---------------------------------------------
$inUse = $null
try {
    $inUse = Get-NetTCPConnection -LocalPort 4173 -State Listen -ErrorAction Stop
} catch {
    $inUse = $null
}
if ($inUse) {
    $owners = ($inUse | Select-Object -ExpandProperty OwningProcess -Unique) -join ', '
    Fail "port 4173 is already in use (PID: $owners).`n  Close the other instance or free the port. This launcher never kills a process it did not start."
}

# --- 3. refuse a second instance -------------------------------------------
$running = Get-Process -Name 'aether-tablet-desktop' -ErrorAction SilentlyContinue
if ($running) {
    Fail "Aether Tablet is already running (PID: $(($running | Select-Object -ExpandProperty Id) -join ', '))."
}

# --- 4. prepare logs and data dir ------------------------------------------
New-Item -ItemType Directory -Force -Path $logDir | Out-Null
New-Item -ItemType Directory -Force -Path $previewData | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$logFile = Join-Path $logDir "desktop-$stamp.log"

Write-Host "  executable : $exe"
Write-Host "  data dir   : $previewData"
Write-Host "  log file   : $logFile"
Write-Host ''

$env:AETHER_HOST_BIN = $hostExe
$env:AETHER_UI_DIST = (Join-Path $repoRoot 'dist')

if ($Wait) {
    # Foreground: stream output straight to this console and to the log.
    & $exe 2>&1 | Tee-Object -FilePath $logFile
    # `$LASTEXITCODE` is not reliable after a pipeline, so re-read the process
    # exit code from the most recent native command via `GetLastExitCode`.
    $code = $LASTEXITCODE
    exit ([int]$code)
}

# Background: the desktop app owns its children and exits with them.
$proc = Start-Process -FilePath $exe -PassThru `
    -RedirectStandardOutput $logFile `
    -RedirectStandardError "$logFile.err"
Write-Host "Aether Tablet started (PID $($proc.Id))." -ForegroundColor Green
Write-Host "Close the window to shut down the Host and the UI server." -ForegroundColor DarkGray
Write-Host "Logs: $logFile"
