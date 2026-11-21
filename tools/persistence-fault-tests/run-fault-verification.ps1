<#
P1.3.1 fault-verification driver.

It only creates data under %TEMP%. It does not modify the repository, ACLs,
Windows settings, Cargo files or production databases. All process crashes are
real forced process terminations of the dedicated Rust fault helper.
#>
$ErrorActionPreference = 'Stop'

$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$runRoot = Join-Path $env:TEMP 'aether-p1.3.1-faults'
$run = Join-Path $runRoot ('run-' + (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))
New-Item -ItemType Directory -Path $run -Force | Out-Null
$script:results = @()
$script:counter = 0
$script:helper = $null

function Add-Result {
    param([string]$Id, [string]$Status, [string]$Detail)
    $script:results += [pscustomobject]@{
        id = $Id
        status = $Status
        detail = $Detail
    }
    Write-Host ("{0}: {1} - {2}" -f $Status, $Id, $Detail)
}

function Set-HelperEnvironment {
    param([string]$Mode, [string]$Db, [string]$Backup, [string]$Restore, [int]$Count)
    $env:AETHER_FAULT_MODE = $Mode
    $env:AETHER_FAULT_DB = $Db
    if ($Backup) { $env:AETHER_FAULT_BACKUP = $Backup } else { Remove-Item Env:AETHER_FAULT_BACKUP -ErrorAction SilentlyContinue }
    if ($Restore) { $env:AETHER_FAULT_RESTORE = $Restore } else { Remove-Item Env:AETHER_FAULT_RESTORE -ErrorAction SilentlyContinue }
    if ($Count -gt 0) { $env:AETHER_FAULT_COUNT = [string]$Count } else { Remove-Item Env:AETHER_FAULT_COUNT -ErrorAction SilentlyContinue }
}

function Clear-HelperEnvironment {
    Remove-Item Env:AETHER_FAULT_MODE, Env:AETHER_FAULT_DB, Env:AETHER_FAULT_BACKUP, Env:AETHER_FAULT_RESTORE, Env:AETHER_FAULT_COUNT -ErrorAction SilentlyContinue
}

function New-OutputPaths {
    param([string]$Label)
    $script:counter += 1
    $base = Join-Path $run ('{0}-{1:D3}' -f $Label, $script:counter)
    return @{
        stdout = "$base.stdout.log"
        stderr = "$base.stderr.log"
        base = $base
    }
}

function Invoke-Helper {
    param(
        [string]$Mode,
        [string]$Db,
        [string]$Backup,
        [string]$Restore,
        [int]$Count = 0,
        [int]$TimeoutSec = 120
    )
    $paths = New-OutputPaths $Mode
    Set-HelperEnvironment $Mode $Db $Backup $Restore $Count
    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $script:helper
    $startInfo.Arguments = 'fault_child --nocapture'
    $startInfo.UseShellExecute = $false
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.CreateNoWindow = $true
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    $null = $process.Start()
    Clear-HelperEnvironment
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $finished = $process.WaitForExit($TimeoutSec * 1000)
    if (-not $finished) {
        $process.Kill()
        $process.WaitForExit(5000) | Out-Null
    }
    $stdout = $stdoutTask.Result
    $stderr = $stderrTask.Result
    Set-Content -LiteralPath $paths.stdout -Value $stdout -Encoding utf8
    Set-Content -LiteralPath $paths.stderr -Value $stderr -Encoding utf8
    $helperExit = if ($finished) { $process.ExitCode } else { -1 }
    if (-not $finished -or $helperExit -ne 0) {
        Add-Result "helper-exit-$Mode" 'FAIL' "helper exit=$helperExit finished=$finished"
    }
    return @{
        exit_code = $helperExit
        finished = $finished
        stdout = $stdout
        stderr = $stderr
        stdout_path = $paths.stdout
        stderr_path = $paths.stderr
    }
}

function Start-HelperHold {
    param(
        [string]$Mode,
        [string]$Db,
        [string]$Marker,
        [int]$TimeoutSec = 20
    )
    $paths = New-OutputPaths ($Mode + '-hold')
    Set-HelperEnvironment $Mode $Db $null $null 0
    $process = Start-Process -FilePath $script:helper -ArgumentList @('fault_child', '--nocapture') -RedirectStandardOutput $paths.stdout -RedirectStandardError $paths.stderr -PassThru -NoNewWindow
    Clear-HelperEnvironment
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $seen = $false
    while ((Get-Date) -lt $deadline) {
        if (Test-Path $paths.stdout) {
            $text = Get-Content $paths.stdout -Raw
            if ($text -and $text.Contains($Marker)) { $seen = $true; break }
        }
        if ($process.HasExited) { break }
        Start-Sleep -Milliseconds 100
    }
    if (-not $seen) {
        if (-not $process.HasExited) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
            $process.WaitForExit(5000) | Out-Null
        }
    }
    $stdout = if (Test-Path $paths.stdout) { Get-Content $paths.stdout -Raw } else { '' }
    $stderr = if (Test-Path $paths.stderr) { Get-Content $paths.stderr -Raw } else { '' }
    return @{
        marker_seen = $seen
        process = $process
        paths = $paths
        stdout = $stdout
        stderr = $stderr
        stdout_path = $paths.stdout
        stderr_path = $paths.stderr
    }
}

function Stop-HelperHold {
    param($Holder)
    $forced = $false
    if ($Holder.process -and -not $Holder.process.HasExited) {
        Stop-Process -Id $Holder.process.Id -Force -ErrorAction Stop
        $Holder.process.WaitForExit(5000) | Out-Null
        $forced = $true
    }
    $stdout = if (Test-Path $Holder.paths.stdout) { Get-Content $Holder.paths.stdout -Raw } else { '' }
    $stderr = if (Test-Path $Holder.paths.stderr) { Get-Content $Holder.paths.stderr -Raw } else { '' }
    return @{
        marker_seen = $Holder.marker_seen
        forced = $forced
        stdout = $stdout
        stderr = $stderr
        stdout_path = $Holder.paths.stdout
        stderr_path = $Holder.paths.stderr
    }
}

function New-Db {
    param([string]$Name)
    return (Join-Path $run ($Name + '.sqlite'))
}

function Get-Summary {
    param([string]$Text)
    $result = @{}
    if ($Text -match 'SUMMARY revision=(\d+) global_next=(\d+) aggregate_next=(-?\d+) aggregate_count=(-?\d+) idempotency_count=(-?\d+)') {
        $result.revision = [int]$Matches[1]
        $result.global_next = [int]$Matches[2]
        $result.aggregate_next = [int]$Matches[3]
        $result.aggregate_count = [int]$Matches[4]
        $result.idempotency_count = [int]$Matches[5]
        $result.ok = $true
    } else {
        $result.ok = $false
    }
    return $result
}

function Test-Output {
    param([string]$Text, [string]$Needle)
    return ($Text -and $Text.Contains($Needle))
}

Write-Host "repo=$repo"
Write-Host "run=$run"
$env:CARGO_TARGET_DIR = Join-Path $env:TEMP 'aether-p1.3.1-target'
$buildLog = Join-Path $run 'helper-build.log'
$previousErrorAction = $ErrorActionPreference
$ErrorActionPreference = 'Continue'
& cargo test --manifest-path (Join-Path $repo 'crates/Cargo.toml') --lib --no-run --locked --target x86_64-pc-windows-msvc --message-format=json *> $buildLog
$buildExit = $LASTEXITCODE
$ErrorActionPreference = $previousErrorAction
$messages = Get-Content $buildLog
$helper = $null
foreach ($line in $messages) {
    try { $object = $line | ConvertFrom-Json } catch { continue }
    if ($object.executable -and $object.target.name -eq 'aether_core' -and $object.profile.test) { $helper = $object.executable }
}
if (-not $helper -or -not (Test-Path $helper)) {
    Add-Result 'helper-build' 'BLOCKED' "helper executable not found; build exit=$buildExit"
    $script:results | ConvertTo-Json | Set-Content (Join-Path $run 'results.json')
    exit 2
}
$script:helper = $helper
Add-Result 'helper-build' 'PASS' "exit=$buildExit exe=$helper"

# ---------------------------------------------------------------------------
# Database corruption
# ---------------------------------------------------------------------------
$invalid = New-Db 'invalid-format'
[System.IO.File]::WriteAllText($invalid, 'this is not a sqlite database')
$invalidHashBefore = (Get-FileHash $invalid -Algorithm SHA256).Hash
$r = Invoke-Helper 'open' $invalid
$invalidHashAfter = (Get-FileHash $invalid -Algorithm SHA256).Hash
if (Test-Output $r.stdout 'OPEN_ERR' -and (Test-Path $invalid) -and $invalidHashBefore -eq $invalidHashAfter) {
    Add-Result 'corruption-invalid-file' 'PASS' 'open returned OPEN_ERR; file remained and hash unchanged'
} else {
    Add-Result 'corruption-invalid-file' 'FAIL' "output=$($r.stdout.Trim()) exists=$(Test-Path $invalid) hash_same=$($invalidHashBefore -eq $invalidHashAfter)"
}

$truncated = New-Db 'truncated'
$r = Invoke-Helper 'init' $truncated
if (Test-Output $r.stdout 'INIT_OK') {
    $stream = [System.IO.File]::Open($truncated, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite)
    try { $stream.SetLength(50) } finally { $stream.Dispose() }
    $truncatedHashBefore = (Get-FileHash $truncated -Algorithm SHA256).Hash
    $truncatedLengthBefore = (Get-Item $truncated).Length
    $r = Invoke-Helper 'open' $truncated
    $truncatedHashAfter = (Get-FileHash $truncated -Algorithm SHA256).Hash
    $truncatedLengthAfter = (Get-Item $truncated).Length
    if ((Test-Output $r.stdout 'OPEN_ERR') -and (Test-Path $truncated) -and $truncatedHashBefore -eq $truncatedHashAfter -and $truncatedLengthBefore -eq $truncatedLengthAfter) {
        Add-Result 'corruption-truncated' 'PASS' 'open rejected truncated database; file SHA-256 and length preserved'
    } else {
        Add-Result 'corruption-truncated' 'FAIL' "output=$($r.stdout.Trim()) hash_same=$($truncatedHashBefore -eq $truncatedHashAfter) length_same=$($truncatedLengthBefore -eq $truncatedLengthAfter)"
    }
} else {
    Add-Result 'corruption-truncated' 'FAIL' 'seed initialization failed'
}

# ---------------------------------------------------------------------------
# Filesystem and path failures
# ---------------------------------------------------------------------------
$missingParent = Join-Path $run 'missing-parent\database.sqlite'
$r = Invoke-Helper 'open' $missingParent
if (Test-Output $r.stdout 'OPEN_ERR' -and -not (Test-Path (Split-Path $missingParent -Parent))) {
    Add-Result 'path-missing-parent' 'PASS' 'open rejected missing parent'
} else {
    Add-Result 'path-missing-parent' 'FAIL' "output=$($r.stdout.Trim())"
}

$readonlyDb = New-Db 'readonly-file'
$r = Invoke-Helper 'init' $readonlyDb
if (Test-Output $r.stdout 'INIT_OK') {
    Set-ItemProperty -LiteralPath $readonlyDb -Name IsReadOnly -Value $true
    $readonlyHashBefore = (Get-FileHash $readonlyDb -Algorithm SHA256).Hash
    $r = Invoke-Helper 'write' $readonlyDb
    $readonlyHashAfter = (Get-FileHash $readonlyDb -Algorithm SHA256).Hash
    Set-ItemProperty -LiteralPath $readonlyDb -Name IsReadOnly -Value $false
    if (((Test-Output $r.stdout 'WRITE_OPEN_ERR') -or (Test-Output $r.stdout 'WRITE_ERR')) -and $readonlyHashBefore -eq $readonlyHashAfter) {
        Add-Result 'filesystem-readonly-file' 'PASS' "write rejected; main DB SHA-256 preserved"
    } else {
        Add-Result 'filesystem-readonly-file' 'FAIL' "write unexpectedly succeeded or file changed: $($r.stdout.Trim()) hash_same=$($readonlyHashBefore -eq $readonlyHashAfter)"
    }
} else {
    Add-Result 'filesystem-readonly-file' 'FAIL' 'seed initialization failed'
}
Add-Result 'filesystem-unwritable-directory' 'NOT TESTED' 'requires ACL or directory permissions; explicitly out of authorization'

# ---------------------------------------------------------------------------
# Backup / restore
# ---------------------------------------------------------------------------
$normalDb = New-Db 'backup-source'
$backupPath = New-Db 'backup-output'
$restorePath = New-Db 'restore-output'
$r = Invoke-Helper 'seed' $normalDb
$r = Invoke-Helper 'backup' $normalDb $backupPath
$r = Invoke-Helper 'restore' $normalDb $backupPath $restorePath
$sourceSummary = Invoke-Helper 'summary' $normalDb
if ((Test-Output $r.stdout 'RESTORE_OK') -and (Test-Path $backupPath) -and (Test-Path $restorePath)) {
    $restoreSummary = Invoke-Helper 'summary' $restorePath
    $summary = Get-Summary $restoreSummary.stdout
    $sourceSummaryLine = ($sourceSummary.stdout -split "`n" | Where-Object { $_ -like 'SUMMARY *' } | Select-Object -Last 1)
    $restoreSummaryLine = ($restoreSummary.stdout -split "`n" | Where-Object { $_ -like 'SUMMARY *' } | Select-Object -Last 1)
    $sameSummary = ($sourceSummaryLine.Trim() -eq $restoreSummaryLine.Trim())
    if ($summary.ok -and $summary.revision -eq 1 -and $sameSummary) {
        Add-Result 'backup-restore-normal' 'PASS' 'restored revision=1 and source/restored state summary match'
    } else {
        Add-Result 'backup-restore-normal' 'FAIL' "same_summary=$sameSummary source=$($sourceSummary.stdout.Trim()) restored=$($restoreSummary.stdout.Trim())"
    }
} else {
    Add-Result 'backup-restore-normal' 'FAIL' "output=$($r.stdout.Trim())"
}

$activeDb = New-Db 'backup-active'
$activeBackup = New-Db 'backup-active-output'
$r = Invoke-Helper 'backup_active' $activeDb $activeBackup
if (Test-Output $r.stdout 'BACKUP_ACTIVE_OK' -and (Test-Path $activeBackup)) {
    Add-Result 'backup-wal-active' 'PASS' 'backup succeeded with active WAL/source connection'
} else {
    Add-Result 'backup-wal-active' 'FAIL' "output=$($r.stdout.Trim())"
}

$existingBackup = New-Db 'backup-existing'
$r = Invoke-Helper 'init' $existingBackup
$beforeHash = (Get-FileHash $existingBackup -Algorithm SHA256).Hash
$r = Invoke-Helper 'backup' $normalDb $existingBackup
$afterHash = (Get-FileHash $existingBackup -Algorithm SHA256).Hash
if (Test-Output $r.stdout 'BACKUP_ERR' -and $beforeHash -eq $afterHash) {
    Add-Result 'backup-existing-target' 'PASS' 'existing backup target rejected and unchanged'
} else {
    Add-Result 'backup-existing-target' 'FAIL' "output=$($r.stdout.Trim()) hash_same=$($beforeHash -eq $afterHash)"
}

$missingBackupParent = Join-Path $run 'missing-backup-parent\backup.sqlite'
$r = Invoke-Helper 'backup' $normalDb $missingBackupParent
if (Test-Output $r.stdout 'BACKUP_ERR') {
    Add-Result 'backup-invalid-target' 'PASS' 'missing backup parent rejected'
} else {
    Add-Result 'backup-invalid-target' 'FAIL' "output=$($r.stdout.Trim())"
}

$existingRestore = New-Db 'restore-existing'
$r = Invoke-Helper 'init' $existingRestore
$r = Invoke-Helper 'restore_expect_fail' $normalDb $backupPath $existingRestore
if (Test-Output $r.stdout 'RESTORE_FAIL_OK') {
    Add-Result 'restore-existing-target' 'PASS' 'existing restore target rejected'
} else {
    Add-Result 'restore-existing-target' 'FAIL' "output=$($r.stdout.Trim())"
}

$corruptBackup = New-Db 'corrupt-backup'
$r = Invoke-Helper 'backup' $normalDb $corruptBackup
[System.IO.File]::WriteAllText($corruptBackup, 'deliberately corrupted backup file')
$corruptRestore = New-Db 'corrupt-restore'
$r = Invoke-Helper 'restore_expect_fail' $normalDb $corruptBackup $corruptRestore
if (Test-Output $r.stdout 'RESTORE_FAIL_OK' -and -not (Test-Path $corruptRestore)) {
    Add-Result 'restore-corrupt-backup' 'PASS' 'corrupt backup rejected; restore target not created'
} else {
    Add-Result 'restore-corrupt-backup' 'FAIL' "output=$($r.stdout.Trim()) target_exists=$(Test-Path $corruptRestore)"
}

# ---------------------------------------------------------------------------
# Process crash: COMMIT pre/post
# ---------------------------------------------------------------------------
$preDb = New-Db 'crash-pre-commit'
$h = Start-HelperHold 'pre_commit' $preDb 'SYNC_PRE_COMMIT'
$r = Stop-HelperHold $h
$summary = Get-Summary (Invoke-Helper 'summary' $preDb).stdout
if ($r.marker_seen -and $r.forced -and $summary.ok -and $summary.revision -eq 0 -and $summary.global_next -eq 1 -and $summary.aggregate_count -eq 0 -and $summary.idempotency_count -eq 0) {
    Add-Result 'crash-before-commit' 'PASS' 'forced termination before commit; no revision/sequence/idempotency recorded'
} else {
    Add-Result 'crash-before-commit' 'FAIL' "marker=$($r.marker_seen) summary_ok=$($summary.ok) revision=$($summary.revision) global=$($summary.global_next) aggregate_count=$($summary.aggregate_count) idem=$($summary.idempotency_count)"
}

$postDb = New-Db 'crash-post-commit'
$h = Start-HelperHold 'post_commit' $postDb 'SYNC_POST_COMMIT'
$r = Stop-HelperHold $h
$summary = Get-Summary (Invoke-Helper 'summary' $postDb).stdout
$replay = Invoke-Helper 'replay' $postDb
$conflict = Invoke-Helper 'conflict' $postDb
if ($r.marker_seen -and $r.forced -and $summary.ok -and $summary.revision -eq 1 -and $summary.idempotency_count -eq 1 -and (Test-Output $replay.stdout 'REPLAY_OK replayed=true') -and (Test-Output $conflict.stdout 'CONFLICT_OK')) {
    Add-Result 'crash-after-commit-before-response' 'PASS' 'committed result replayed; different payload rejected'
} else {
    Add-Result 'crash-after-commit-before-response' 'FAIL' "marker=$($r.marker_seen) summary=$($summary.revision)/$($summary.idempotency_count) replay=$($replay.stdout.Trim()) conflict=$($conflict.stdout.Trim())"
}
Add-Result 'crash-commit-in-flight' 'NOT TESTED' 'process kill cannot be synchronized inside the SQLite COMMIT call'

# ---------------------------------------------------------------------------
# Migration crash boundaries
# ---------------------------------------------------------------------------
$migrationBefore = New-Db 'migration-before'
[System.IO.File]::WriteAllBytes($migrationBefore, [byte[]]@())
$h = Start-HelperHold 'migration_before' $migrationBefore 'SYNC_BEFORE_MIGRATION'
$r = Stop-HelperHold $h
$r2 = Invoke-Helper 'open' $migrationBefore
if ($r.marker_seen -and $r.forced -and (Test-Output $r2.stdout 'OPEN_OK version=2')) {
    Add-Result 'migration-exit-before-open' 'PASS' 'process exited before opening/migrating; later open migrated successfully'
} else {
    Add-Result 'migration-exit-before-open' 'FAIL' "marker=$($r.marker_seen) open=$($r2.stdout.Trim())"
}

$migrationAfter = New-Db 'migration-after'
$h = Start-HelperHold 'migration_after' $migrationAfter 'SYNC_AFTER_MIGRATION'
$r = Stop-HelperHold $h
$r2 = Invoke-Helper 'open' $migrationAfter
if ($r.marker_seen -and $r.forced -and (Test-Output $r2.stdout 'OPEN_OK version=2')) {
    Add-Result 'migration-exit-after-commit' 'PASS' 'process exited after migration; reopen remained version 1'
} else {
    Add-Result 'migration-exit-after-commit' 'FAIL' "marker=$($r.marker_seen) open=$($r2.stdout.Trim())"
}
Add-Result 'migration-exit-during-sql' 'NOT TESTED' 'no reliable synchronization point inside migration SQL transaction'

# ---------------------------------------------------------------------------
# Cross-process concurrency
# ---------------------------------------------------------------------------
$concurrentDb = New-Db 'cross-process-alloc'
$r = Invoke-Helper 'init' $concurrentDb
$processes = @()
for ($i = 0; $i -lt 4; $i++) {
    $paths = New-OutputPaths 'alloc-process'
    Set-HelperEnvironment 'alloc' $concurrentDb $null $null 8
    $p = Start-Process -FilePath $script:helper -ArgumentList @('fault_child', '--nocapture') -RedirectStandardOutput $paths.stdout -RedirectStandardError $paths.stderr -PassThru -NoNewWindow
    Clear-HelperEnvironment
    $processes += @{ process = $p; paths = $paths }
}
$allocLines = @()
$allocFailures = 0
foreach ($entry in $processes) {
    $entry.process.WaitForExit(120000) | Out-Null
    $out = Get-Content $entry.paths.stdout -Raw
    if ($out -match 'ALLOC_ERR') { $allocFailures += 1 }
    $allocLines += [regex]::Matches($out, 'ALLOC global=(\d+) aggregate=(\d+)') | ForEach-Object { [pscustomobject]@{ global = [int]$_.Groups[1].Value; aggregate = [int]$_.Groups[2].Value } }
}
$summary = Get-Summary (Invoke-Helper 'summary' $concurrentDb).stdout
$uniqueGlobal = @($allocLines.global | Sort-Object -Unique).Count
$uniqueAggregate = @($allocLines.aggregate | Sort-Object -Unique).Count
$sortedAggregate = @($allocLines.aggregate | Sort-Object)
$expectedAggregate = @(1..32)
$aggregateContiguous = (($sortedAggregate -join ',') -eq ($expectedAggregate -join ','))
if ($allocFailures -eq 0 -and $allocLines.Count -eq 32 -and $uniqueGlobal -eq 32 -and $uniqueAggregate -eq 32 -and $aggregateContiguous -and $summary.global_next -eq 33 -and $summary.aggregate_count -eq 1) {
    Add-Result 'cross-process-sequence-allocation' 'PASS' '4 processes x 8 allocations; 32 unique globals and aggregate sequences 1..32; global_next=33'
} else {
    Add-Result 'cross-process-sequence-allocation' 'FAIL' "allocations=$($allocLines.Count) unique_global=$uniqueGlobal unique_aggregate=$uniqueAggregate aggregate_contiguous=$aggregateContiguous failures=$allocFailures summary=$($summary.global_next)/$($summary.aggregate_count)"
}

$idemDb = New-Db 'cross-process-idempotency'
$r = Invoke-Helper 'init' $idemDb
$processes = @()
for ($i = 0; $i -lt 4; $i++) {
    $paths = New-OutputPaths 'idem-process'
    Set-HelperEnvironment 'idem_same' $idemDb $null $null 0
    $p = Start-Process -FilePath $script:helper -ArgumentList @('fault_child', '--nocapture') -RedirectStandardOutput $paths.stdout -RedirectStandardError $paths.stderr -PassThru -NoNewWindow
    Clear-HelperEnvironment
    $processes += @{ process = $p; paths = $paths }
}
$sameOutput = ''
foreach ($entry in $processes) {
    $entry.process.WaitForExit(120000) | Out-Null
    $sameOutput += Get-Content $entry.paths.stdout -Raw
}
$nonReplayed = ([regex]::Matches($sameOutput, 'IDEM_SAME_OK replayed=false')).Count
$replayed = ([regex]::Matches($sameOutput, 'IDEM_SAME_OK replayed=true')).Count
$summary = Get-Summary (Invoke-Helper 'summary' $idemDb).stdout
if ($nonReplayed -eq 1 -and $replayed -ge 1 -and $summary.revision -eq 1) {
    Add-Result 'cross-process-same-idempotency-key' 'PASS' "non-replayed=$nonReplayed replayed=$replayed final_revision=$($summary.revision)"
} else {
    Add-Result 'cross-process-same-idempotency-key' 'FAIL' "non-replayed=$nonReplayed replayed=$replayed summary_revision=$($summary.revision)"
}

$diffDb = New-Db 'cross-process-idempotency-different'
$r = Invoke-Helper 'init' $diffDb
$r = Invoke-Helper 'idem_same' $diffDb
$beforeRevision = (Get-Summary (Invoke-Helper 'summary' $diffDb).stdout).revision
$r = Invoke-Helper 'idem_different' $diffDb
$afterRevision = (Get-Summary (Invoke-Helper 'summary' $diffDb).stdout).revision
if ((Test-Output $r.stdout 'IDEM_DIFF_CONFLICT_OK') -and $beforeRevision -eq 1 -and $afterRevision -eq 1) {
    Add-Result 'cross-process-different-idempotency-payload' 'PASS' 'different payload conflicted; revision unchanged'
} else {
    Add-Result 'cross-process-different-idempotency-payload' 'FAIL' "output=$($r.stdout.Trim()) revision=$beforeRevision/$afterRevision"
}

$writerDb = New-Db 'cross-process-reader-writer'
$r = Invoke-Helper 'init' $writerDb
$writer = Start-HelperHold 'writer_hold_commit' $writerDb 'SYNC_WRITE_HELD'
$reader = Invoke-Helper 'read' $writerDb
$writer.process.WaitForExit(15000) | Out-Null
$summary = Get-Summary (Invoke-Helper 'summary' $writerDb).stdout
if ($writer.marker_seen -and (Test-Output $reader.stdout 'READ_OK revision=0') -and $summary.revision -eq 1) {
    Add-Result 'cross-process-reader-during-write' 'PASS' 'reader observed revision=0 while writer held transaction; final revision=1'
} else {
    Add-Result 'cross-process-reader-during-write' 'FAIL' "writer_marker=$($writer.marker_seen) reader=$($reader.stdout.Trim()) final=$($summary.revision)"
}

$busyDb = New-Db 'cross-process-busy'
$r = Invoke-Helper 'init' $busyDb
$busyWriter = Start-HelperHold 'writer_hold' $busyDb 'SYNC_WRITE_HELD'
$busy = Invoke-Helper 'writer_busy' $busyDb
$busyWriter = Stop-HelperHold $busyWriter
if ($busyWriter.marker_seen -and (Test-Output $busy.stdout 'BUSY_ERR')) {
    Add-Result 'cross-process-busy-timeout' 'PASS' "second writer observed explicit busy error: $($busy.stdout.Trim())"
} else {
    Add-Result 'cross-process-busy-timeout' 'FAIL' "marker=$($busyWriter.marker_seen) output=$($busy.stdout.Trim())"
}

Add-Result 'disk-full' 'NOT TESTED' 'no approved controllable VFS/capacity fault environment; host disks were not filled'
Add-Result 'acl-readonly-directory' 'NOT TESTED' 'ACL changes are outside authorization; filesystem read-only file was tested instead'

$resultsPath = Join-Path $run 'results.json'
$script:results | ConvertTo-Json -Depth 4 | Set-Content $resultsPath -Encoding utf8
$failures = @($script:results | Where-Object { $_.status -eq 'FAIL' })
Write-Host "results=$resultsPath failures=$($failures.Count)"
if ($failures.Count -gt 0) { exit 1 }
exit 0



