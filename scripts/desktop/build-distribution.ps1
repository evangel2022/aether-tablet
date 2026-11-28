<#
.SYNOPSIS
  Build a self-contained, distributable Aether Tablet folder layout.

.DESCRIPTION
  Produces a directory that runs from anywhere:

    <out>\AetherTablet.exe        the Tauri desktop shell (renamed)
    <out>\aether-core.exe         the Rust Host, shipped beside the app
    <out>\ui\                     the production React build
    <out>\Start Aether Tablet.cmd double-click entry point
    <out>\Stop Aether Tablet.cmd  fallback stop
    <out>\View Logs.cmd           opens the log folder

  The desktop shell resolves the Host and UI relative to its OWN executable
  first (see `host_candidates` / `ui_candidates` in src-tauri/src/lib.rs), so the
  output folder can be copied, zipped or installed anywhere.

  Never elevates, never downloads anything, exits non-zero on failure.
#>
[CmdletBinding()]
param(
    [string]$OutDir
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $repoRoot

if (-not $OutDir) {
    $OutDir = Join-Path $repoRoot 'dist-desktop'
}

function Step($m) { Write-Host "`n=== $m ===" -ForegroundColor Cyan }
function Fail($m) { Write-Host "ERROR: $m" -ForegroundColor Red; exit 1 }

$env:RUSTUP_TOOLCHAIN = if ($env:RUSTUP_TOOLCHAIN) { $env:RUSTUP_TOOLCHAIN } else { 'stable' }

Write-Host "Aether Tablet — distribution build" -ForegroundColor White
Write-Host "  output: $OutDir"

# --- 1. UI ------------------------------------------------------------------
Step 'Building the React UI'
& npm run p04b:build
if ($LASTEXITCODE -ne 0) { Fail 'UI build failed' }
if (-not (Test-Path 'dist/index.html')) { Fail 'dist/index.html missing' }

# --- 2. Rust Host -----------------------------------------------------------
Step 'Building the Rust Host (aether-core)'
& rustup run $env:RUSTUP_TOOLCHAIN cargo build --release --offline --manifest-path crates/Cargo.toml -p aether-host --bin aether-core
if ($LASTEXITCODE -ne 0) { Fail 'Host build failed' }
$hostExe = Join-Path $repoRoot 'crates/target/release/aether-core.exe'
if (-not (Test-Path $hostExe)) { Fail "Host binary missing: $hostExe" }

# --- 3. desktop shell ------------------------------------------------------
Step 'Building the Tauri desktop shell'
& rustup run $env:RUSTUP_TOOLCHAIN cargo build --release --manifest-path src-tauri/Cargo.toml
if ($LASTEXITCODE -ne 0) { Fail 'Desktop shell build failed' }
$desktopExe = Join-Path $repoRoot 'src-tauri/target/release/aether-tablet-desktop.exe'
if (-not (Test-Path $desktopExe)) { Fail "Desktop executable missing: $desktopExe" }

# --- 4. assemble -----------------------------------------------------------
Step "Assembling $OutDir"
if (Test-Path $OutDir) { Remove-Item -Recurse -Force $OutDir }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $OutDir 'ui') | Out-Null

Copy-Item -LiteralPath $desktopExe -Destination (Join-Path $OutDir 'AetherTablet.exe')
Copy-Item -LiteralPath $hostExe -Destination (Join-Path $OutDir 'aether-core.exe')
Copy-Item -Path (Join-Path $repoRoot 'dist/*') -Destination (Join-Path $OutDir 'ui') -Recurse -Force

# Entry points. Kept as .cmd so a double-click needs no PowerShell window.
$startCmd = @'
@echo off
setlocal
rem Aether Tablet — double-click launcher.
rem Starts the desktop app, which owns the Rust Host and the local UI server.
rem No elevation, no downloads.
cd /d "%~dp0"
if not exist "AetherTablet.exe" (
  echo ERROR: AetherTablet.exe is missing from this folder.
  pause
  exit /b 1
)
if not exist "aether-core.exe" (
  echo ERROR: aether-core.exe is missing from this folder.
  pause
  exit /b 1
)
if not exist "ui\index.html" (
  echo ERROR: ui\index.html is missing from this folder.
  pause
  exit /b 1
)
rem Best-effort single-instance guard: a second launch is refused rather than
rem racing for the UI port and the Host data directory.
tasklist /FI "IMAGENAME eq AetherTablet.exe" 2>nul | find /I "AetherTablet.exe" >nul
if not errorlevel 1 (
  echo Aether Tablet is already running.
  exit /b 1
)
start "" "AetherTablet.exe"
exit /b 0
'@
Set-Content -LiteralPath (Join-Path $OutDir 'Start Aether Tablet.cmd') -Value $startCmd -Encoding ascii

$stopCmd = @'
@echo off
setlocal
rem Fallback stop. Closing the window is the normal way to quit.
cd /d "%~dp0"
tasklist /FI "IMAGENAME eq AetherTablet.exe" 2>nul | find /I "AetherTablet.exe" >nul
if errorlevel 1 (
  echo Aether Tablet is not running.
  exit /b 0
)
taskkill /IM AetherTablet.exe >nul 2>&1
echo Stopped Aether Tablet.
exit /b 0
'@
Set-Content -LiteralPath (Join-Path $OutDir 'Stop Aether Tablet.cmd') -Value $stopCmd -Encoding ascii

$logsCmd = @'
@echo off
setlocal
cd /d "%~dp0"
set "LOGSDIR=%LOCALAPPDATA%\Aether Tablet Preview\logs"
if not exist "%LOGSDIR%" mkdir "%LOGSDIR%" >nul 2>&1
start "" explorer "%LOGSDIR%"
exit /b 0
'@
Set-Content -LiteralPath (Join-Path $OutDir 'View Logs.cmd') -Value $logsCmd -Encoding ascii

# --- 5. verify -------------------------------------------------------------
Step 'Verifying the assembled layout'
$required = @(
    'AetherTablet.exe',
    'aether-core.exe',
    'ui\index.html',
    'Start Aether Tablet.cmd',
    'Stop Aether Tablet.cmd',
    'View Logs.cmd'
)
$missing = @()
foreach ($item in $required) {
    if (-not (Test-Path (Join-Path $OutDir $item))) { $missing += $item }
}
if ($missing.Count -gt 0) { Fail ("missing from output: " + ($missing -join ', ')) }

$totalMb = [math]::Round(((Get-ChildItem -Recurse -File $OutDir | Measure-Object Length -Sum).Sum / 1MB), 1)
$exeMb = [math]::Round((Get-Item (Join-Path $OutDir 'AetherTablet.exe')).Length / 1MB, 1)

Write-Host "`nDISTRIBUTION OK" -ForegroundColor Green
Write-Host "  folder  : $OutDir"
Write-Host "  exe     : $(Join-Path $OutDir 'AetherTablet.exe')  ($exeMb MB)"
Write-Host "  total   : $totalMb MB"
Write-Host "`nDouble-click: $(Join-Path $OutDir 'Start Aether Tablet.cmd')`n"
exit 0
