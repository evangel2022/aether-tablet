<#
.SYNOPSIS
  Build the Aether Tablet desktop preview (UI + Host binary + desktop shell).

.DESCRIPTION
  Produces everything the launcher needs:
    - dist/                                     built React UI
    - crates/target/release/aether-core.exe     Rust Host
    - src-tauri/target/release/aether-tablet-desktop.exe

  Never downloads or runs remote scripts, never elevates, and exits non-zero on
  any failure so a broken build cannot look like a working one.
#>
[CmdletBinding()]
param(
    [switch]$Debug
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

$env:RUSTUP_TOOLCHAIN = if ($env:RUSTUP_TOOLCHAIN) { $env:RUSTUP_TOOLCHAIN } else { 'stable' }
$profile = if ($Debug) { 'debug' } else { 'release' }

function Step($message) { Write-Host "`n=== $message ===" -ForegroundColor Cyan }
function Fail($message) { Write-Host "ERROR: $message" -ForegroundColor Red; exit 1 }

Write-Host "Aether Tablet — desktop build ($profile)" -ForegroundColor White

# --- 0. preconditions -------------------------------------------------------
Step 'Checking toolchain'
foreach ($tool in @('node', 'npm')) {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { Fail "$tool is not on PATH" }
}
$cargoArgs = if ($env:RUSTUP_TOOLCHAIN) { @('run', $env:RUSTUP_TOOLCHAIN, 'cargo') } else { @('cargo') }
if (-not (Get-Command rustup -ErrorAction SilentlyContinue) -and -not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Fail 'cargo/rustup is not on PATH'
}
Write-Host "  node $(node --version)"
Write-Host "  toolchain $env:RUSTUP_TOOLCHAIN"

# --- 1. UI ------------------------------------------------------------------
Step 'Building the React UI (vite build)'
& npm run p04b:build
if ($LASTEXITCODE -ne 0) { Fail 'UI build failed' }
if (-not (Test-Path 'dist/index.html')) { Fail 'dist/index.html missing after build' }
Write-Host '  dist/ ready'

# --- 2. Rust Host -----------------------------------------------------------
Step 'Building the Rust Host (aether-core)'
$cargoProfile = if ($Debug) { @() } else { @('--release') }
& rustup @cargoArgs @cargoProfile --manifest-path crates/Cargo.toml -p aether-host --bin aether-core
if ($LASTEXITCODE -ne 0) { Fail 'Host build failed' }
$hostExe = Join-Path $repoRoot "crates/target/$profile/aether-core.exe"
if (-not (Test-Path $hostExe)) { Fail "Host binary missing: $hostExe" }
Write-Host "  $hostExe"

# --- 3. desktop shell -------------------------------------------------------
Step 'Building the Tauri desktop shell'
& rustup run $env:RUSTUP_TOOLCHAIN cargo build $cargoProfile --manifest-path src-tauri/Cargo.toml
if ($LASTEXITCODE -ne 0) { Fail 'Desktop shell build failed' }

$exeName = 'aether-tablet-desktop.exe'
$desktopExe = Join-Path $repoRoot "src-tauri/target/$profile/$exeName"
if (-not (Test-Path $desktopExe)) { Fail "Desktop executable missing: $desktopExe" }

Write-Host "`nBUILD OK" -ForegroundColor Green
Write-Host "  desktop : $desktopExe"
Write-Host "  host    : $hostExe"
Write-Host "  ui      : $(Join-Path $repoRoot 'dist')"
Write-Host "`nLaunch it with:  $PSScriptRoot\start-aether-tablet.ps1`n"
