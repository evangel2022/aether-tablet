<#
.SYNOPSIS
    P1-2E-B2-5 Phase 2B: build the Feature Host into an isolated output directory.

.DESCRIPTION
    Builds `aether-core` (the Host binary) twice:

      1. the ordinary, production-shaped binary, into <OutDir>\release\  —
         used for the crash-restart recovery phase, because the Feature build
         would reinstall the blocking executor on restart;
      2. the Feature binary, with `agent-executor-injection`, into
         <OutDir>\feature\ — used only for holding an attempt in flight.

    Both land under a dedicated output directory. Nothing here writes to
    `dist-desktop`, to `crates/target`, or to any installed Aether binaries.

    A dedicated target directory keeps the two builds from touching the shared
    workspace artifacts, so a later ordinary build cannot silently reuse the
    Feature compilation of the same crate.

.OUTPUTS
    JSON on stdout: feature_exe, feature_sha256, ordinary_exe, ordinary_sha256,
    out_dir, target_dir.
#>

[CmdletBinding()]
param(
    # Isolated output directory. Must not be dist-desktop or a cargo target dir.
    [string] $OutDir = (Join-Path $env:LOCALAPPDATA 'AetherTablet-B2-5-Test\bin'),

    # Dedicated cargo target dir for these two builds.
    [string] $TargetDir = (Join-Path $env:LOCALAPPDATA 'AetherTablet-B2-5-Test\cargo-target')
)

$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$manifest = Join-Path $repoRoot 'crates/Cargo.toml'
if (-not (Test-Path -LiteralPath $manifest)) {
    throw "workspace manifest not found: $manifest"
}

function Resolve-FullPath([string] $path) {
    return [System.IO.Path]::GetFullPath($path).TrimEnd('\')
}

$outFull = Resolve-FullPath $OutDir
$targetFull = Resolve-FullPath $TargetDir

# ---------------------------------------------------------------------------
# Isolation guards: never write near the distribution or a shipped binary
# ---------------------------------------------------------------------------

foreach ($forbidden in @(
    (Resolve-FullPath (Join-Path $repoRoot 'dist-desktop')),
    (Resolve-FullPath (Join-Path $repoRoot 'crates\target')),
    (Resolve-FullPath (Join-Path $repoRoot 'src-tauri\target')),
    (Resolve-FullPath (Join-Path $env:LOCALAPPDATA 'Programs\Aether Tablet')),
    (Resolve-FullPath (Join-Path $env:LOCALAPPDATA 'Aether Tablet Preview')),
    (Resolve-FullPath (Join-Path $env:LOCALAPPDATA 'AetherOS'))
)) {
    if ($outFull -eq $forbidden -or $outFull.StartsWith($forbidden + '\')) {
        throw "refusing to build into '$outFull': it overlaps '$forbidden'"
    }
    if ($targetFull -eq $forbidden -or $targetFull.StartsWith($forbidden + '\')) {
        throw "refusing to use target dir '$targetFull': it overlaps '$forbidden'"
    }
}

$featureOut = Join-Path $outFull 'feature'
$ordinaryOut = Join-Path $outFull 'ordinary'
New-Item -ItemType Directory -Force -Path $featureOut | Out-Null
New-Item -ItemType Directory -Force -Path $ordinaryOut | Out-Null

$env:RUSTUP_TOOLCHAIN = 'stable'
$env:CARGO_NET_OFFLINE = 'true'
$env:CARGO_TARGET_DIR = $targetFull


# ---------------------------------------------------------------------------
# Build 1: ordinary (production-shaped) Host
# ---------------------------------------------------------------------------

Write-Host "building ordinary host (no features)..."
& rustup run stable cargo build --offline --manifest-path $manifest `
    --package aether-host --bin aether-core
if ($LASTEXITCODE -ne 0) { throw "ordinary build failed (exit $LASTEXITCODE)" }

$ordinaryExe = Join-Path $targetFull 'debug\aether-core.exe'
if (-not (Test-Path -LiteralPath $ordinaryExe)) {
    throw "ordinary build produced no binary at $ordinaryExe"
}
$ordinaryDest = Join-Path $ordinaryOut 'aether-core.exe'
Copy-Item -LiteralPath $ordinaryExe -Destination $ordinaryDest -Force

# ---------------------------------------------------------------------------
# Build 2: Feature Host
# ---------------------------------------------------------------------------

Write-Host "building feature host (--features agent-executor-injection)..."
& rustup run stable cargo build --offline --manifest-path $manifest `
    --package aether-host --bin aether-core --features agent-executor-injection
if ($LASTEXITCODE -ne 0) { throw "feature build failed (exit $LASTEXITCODE)" }

$featureExe = Join-Path $targetFull 'debug\aether-core.exe'
if (-not (Test-Path -LiteralPath $featureExe)) {
    throw "feature build produced no binary at $featureExe"
}
$featureDest = Join-Path $featureOut 'aether-core.exe'
Copy-Item -LiteralPath $featureExe -Destination $featureDest -Force

# ---------------------------------------------------------------------------
# Verify the two binaries are genuinely different builds
# ---------------------------------------------------------------------------

$ordinarySha = (Get-FileHash -LiteralPath $ordinaryDest -Algorithm SHA256).Hash
$featureSha = (Get-FileHash -LiteralPath $featureDest -Algorithm SHA256).Hash

if ($ordinarySha -eq $featureSha) {
    throw "the ordinary and feature binaries are byte-identical; the feature did not take effect"
}

# The feature binary must carry the injection entry point; the ordinary one must
# not. A string scan is enough here because both names are literal symbols.
function Read-Ascii([string] $path) {
    return [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($path))
}
$featureText = Read-Ascii $featureDest
$ordinaryText = Read-Ascii $ordinaryDest

$signal = 'b2-5_agent_entered'
if (-not $featureText.Contains($signal)) {
    throw "feature binary does not contain the '$signal' signal string"
}
if ($ordinaryText.Contains($signal)) {
    throw "ordinary binary unexpectedly contains the '$signal' signal string"
}

Write-Host "feature : $featureDest  sha256=$featureSha"
Write-Host "ordinary: $ordinaryDest  sha256=$ordinarySha"

[ordered]@{
    out_dir        = $outFull
    target_dir     = $targetFull
    feature_exe    = $featureDest
    feature_sha256 = $featureSha
    ordinary_exe   = $ordinaryDest
    ordinary_sha256 = $ordinarySha
} | ConvertTo-Json -Depth 3
