param([switch]$Stress, [int]$StageTimeoutSeconds = 900)
$ErrorActionPreference = 'Stop'
if ($StageTimeoutSeconds -lt 1) { throw 'StageTimeoutSeconds must be positive.' }
$project = Split-Path -Parent $PSScriptRoot
$run = Join-Path $project ('event-pipeline-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
$log = $run + '.log'
New-Item -ItemType Directory -Path $run | Out-Null
$failures = New-Object 'System.Collections.Generic.List[string]'
$skipped = New-Object 'System.Collections.Generic.List[string]'
$blocked = New-Object 'System.Collections.Generic.List[string]'
$failedStages = 0
$coverageWritten = $false
$stageNumber = 0
$logFailed = $false
$logEncoding = [System.Text.UTF8Encoding]::new($true)

function Write-RunLog([string]$Line) {
    # Avoid the PowerShell 5.1 content provider's append/read-stream path.
    # Native stage logs are independent; a summary-log error must not skip tests.
    try {
        [System.IO.File]::AppendAllText($log, $Line + [Environment]::NewLine, $logEncoding)
    } catch {
        if (-not $script:logFailed) {
            Write-Host ("Summary log write failed: {0}. Continuing; native logs: {1}" -f $_.Exception.Message, $run) -ForegroundColor Red
        }
        $script:logFailed = $true
    }
    Write-Host $Line
}
function Get-SourceFingerprint {
    # Hash actual build/test inputs, not an archive name that may describe older bytes.
    # Ordinal path ordering and UTF-8 make the inventory independent of host locale.
    $paths = New-Object 'System.Collections.Generic.List[string]'
    foreach ($name in @('Cargo.toml', 'Cargo.lock')) { $paths.Add($name) }
    foreach ($name in @('protocol', 'core', 'ui', 'tools', '.cargo')) {
        $directory = Join-Path $project $name
        if (-not (Test-Path -LiteralPath $directory -PathType Container)) { continue }
        $pending = New-Object 'System.Collections.Generic.Stack[string]'
        $pending.Push($directory)
        while ($pending.Count -gt 0) {
            foreach ($item in Get-ChildItem -LiteralPath $pending.Pop() -Force) {
                if ($item.PSIsContainer) {
                    if ($item.Name -notin @('target', '.git', 'fixes')) { $pending.Push($item.FullName) }
                } else {
                    $paths.Add($item.FullName.Substring($project.Length + 1).Replace('\', '/'))
                }
            }
        }
    }
    $paths.Sort([StringComparer]::Ordinal)
    $inventory = New-Object System.Text.StringBuilder
    foreach ($relative in $paths) {
        $digest = (Get-FileHash -LiteralPath (Join-Path $project $relative) -Algorithm SHA256).Hash.ToLowerInvariant()
        $null = $inventory.Append($relative).Append([char]0).Append($digest).Append("`n")
    }
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($inventory.ToString())
        $digest = [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
        return "sha256=$digest files=$($paths.Count) format=path-NUL-sha256-LF"
    } finally { $sha.Dispose() }
}
function Invoke-CargoStage([string]$Name, [string]$Command, [switch]$ExactTest) {
    $script:stageNumber++
    $stageLog = Join-Path $run ('{0:D3}.log' -f $script:stageNumber)
    $stageCmd = Join-Path $run ('{0:D3}.cmd' -f $script:stageNumber)
    Write-RunLog ("BEGIN {0} {1:o}" -f $Name, (Get-Date))
    Write-RunLog $Command
    $devLogMode = if ($Command -match '(?:^|[, /])(?:screen-fix-core/|screen-fix/)?dev-log(?:[, ]|$)') { 'enabled' } else { 'disabled' }
    Write-RunLog "MODE dev_log=$devLogMode"
    Write-RunLog "Native output: $stageLog"
    # Native output goes directly to disk, independently of PowerShell's pipeline.
    # Keep cmd's exit footer even if the outer host closes before reading output.
    # Commands are fixed or validated Rust test names, never arbitrary user text.
    @('@echo off', ($Command + ' > "' + $stageLog + '" 2>&1'),
        'set "stage_exit=%errorlevel%"', ('>> "' + $stageLog + '" echo NATIVE_EXIT=%stage_exit%'),
        'exit /b %stage_exit%') | Set-Content -LiteralPath $stageCmd -Encoding Default
    $process = Start-Process -FilePath $env:ComSpec -ArgumentList ('/d /s /c ""' + $stageCmd + '""') -WorkingDirectory $project -NoNewWindow -PassThru
    $null = $process.Handle # Retain the native handle while waiting (Windows PowerShell 5.1).
    $timedOut = $false
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while (-not $process.WaitForExit(250)) {
        Write-Progress -Activity $Name -Status ("Elapsed {0:N0}s; native output: {1}" -f $watch.Elapsed.TotalSeconds, $stageLog)
        if ($watch.Elapsed.TotalSeconds -ge $StageTimeoutSeconds) {
            $timedOut = $true
            & "$env:SystemRoot\System32\taskkill.exe" /PID $process.Id /T /F | Out-Host
            if (-not $process.WaitForExit(10000)) { throw "Could not stop timed-out stage $Name; refusing overlapping GPU tests." }
            break
        }
    }
    Write-Progress -Activity $Name -Completed
    $process.WaitForExit()
    $code = $process.ExitCode
    $process.Dispose()
    $lines = @(Get-Content -LiteralPath $stageLog -ErrorAction Stop)
    foreach ($line in $lines) { Write-RunLog ([string]$line) }
    $footer = @($lines | Where-Object { $_ -match '^NATIVE_EXIT=-?\d+$' })
    $failed = $timedOut -or $null -eq $code -or $code -ne 0 -or $footer.Count -ne 1
    if ($footer.Count -eq 1 -and $footer[0] -ne 'NATIVE_EXIT=0') { $failed = $true }
    if ($ExactTest -and -not ($lines -match '^test result: ok\. 1 passed; 0 failed;')) { $failed = $true }
    $hex = if ($null -eq $code) { "unknown" } else { "0x{0:X8}" -f [int32]$code }
    Write-RunLog ("END {0} exit={1} hex={2} timed_out={3} {4:o}" -f $Name, $code, $hex, $timedOut, (Get-Date))
    $reason = 'none'
    if ($timedOut) { $reason = 'timeout' }
    elseif ($failed -and ($lines -match '^error\[E[0-9]+\]:|^error: could not compile ')) { $reason = 'compilation' }
    elseif ($null -eq $code) { $reason = 'missing_exit_code' }
    elseif ($code -ne 0) { $reason = 'nonzero_exit' }
    elseif ($footer.Count -ne 1 -or $footer[0] -ne 'NATIVE_EXIT=0') { $reason = 'invalid_exit_footer' }
    elseif ($failed) { $reason = 'expected_single_test_result_missing' }
    $status = if ($failed) { 'FAIL' } else { 'PASS' }
    Write-RunLog ("STAGE_RESULT status={0} reason={1} name={2}" -f $status, $reason, $Name)
    if ($failed) {
        $script:failedStages++
        $failures.Add("$Name (reason=$reason, exit=$code, timeout=$timedOut)")
    }
    return [PSCustomObject]@{ Failed = $failed; Reason = $reason; Lines = $lines }
}
Push-Location $project
try {
    Write-RunLog ("START {0:o} PowerShell={1}" -f (Get-Date), $PSVersionTable.PSVersion)
    $sourceFingerprint = Get-SourceFingerprint
    Write-RunLog "SOURCE $sourceFingerprint"
    Write-RunLog ("WORKLOAD stress={0} seconds={1} repeats={2}" -f $Stress, $env:SCREEN_FIX_STRESS_SECONDS, $env:SCREEN_FIX_STRESS_REPEATS)
    Write-RunLog 'Requires an interactive Windows desktop, D3D11 and Media Foundation. Hardware tests run in isolated processes.'
    $null = Invoke-CargoStage 'workspace without dev-log' 'cargo test --workspace --release --no-fail-fast -- --nocapture --test-threads=1'
    $null = Invoke-CargoStage 'workspace with dev-log' 'cargo test --workspace --release --no-fail-fast --features screen-fix-core/dev-log,screen-fix/dev-log -- --nocapture --test-threads=1'
    $null = Invoke-CargoStage 'recorder build' 'cargo build --release -p screen-fix --features dev-log'
    # All currently ignored fixtures belong to these two library targets.
    # Discovery avoids silent omissions when a fixture is renamed or added.
    foreach ($target in @(
        'cargo test -p screen-fix-core --release --lib --features dev-log',
        'cargo test -p screen-fix-native-observation --release --lib --features context'
    )) {
        $listed = Invoke-CargoStage "discover ignored: $target" ($target + ' -- --ignored --list')
        if ($listed.Failed) {
            $blocked.Add($target)
            Write-RunLog ("BLOCKED group={0} reason=discovery_failed cause={1} test_count=unknown" -f $target, $listed.Reason)
            continue
        }
        $names = @($listed.Lines | Where-Object { $_ -match '^([A-Za-z0-9_:]+): test$' } | ForEach-Object { $_.Substring(0, $_.Length - 6) })
        if ($names.Count -eq 0) {
            $failures.Add("No ignored tests discovered: $target")
            $blocked.Add($target)
            Write-RunLog ("BLOCKED group={0} reason=no_tests_discovered test_count=unknown" -f $target)
            continue
        }
        Write-RunLog ("DISCOVERED group={0} tests={1}" -f $target, $names.Count)
        foreach ($name in $names) {
            if (-not $Stress -and ($name.EndsWith('::large_frame_stress_matrix') -or $name.EndsWith('::history_performance_stress_matrix') -or $name.EndsWith('::registration_dependency_stress_matrix') -or $name.EndsWith('::png_live_correction_stress_matrix') -or $name.EndsWith('::joint_capture_registration_stress'))) {
                $skipped.Add($name)
                Write-RunLog "SKIP $name (enable -Stress; minutes, about 1 GiB RAM and substantial disk writes)"
                continue
            }
            $null = Invoke-CargoStage $name ($target + ' ' + $name + ' -- --exact --ignored --nocapture --test-threads=1') -ExactTest
            if ($Stress -and $name.EndsWith('::history_performance_stress_matrix')) {
                $null = Invoke-CargoStage ($name + ' without dev-log') (
                    'cargo test -p screen-fix-core --release --lib --no-default-features ' + $name + ' -- --exact --ignored --nocapture --test-threads=1') -ExactTest
            }
        }
    }
    $finalFingerprint = Get-SourceFingerprint
    Write-RunLog "SOURCE_END $finalFingerprint"
    if ($finalFingerprint -ne $sourceFingerprint) { $failures.Add('Source changed during the matrix; results do not identify one source revision.') }
    if ($script:logFailed) { $failures.Add("Summary log was not completely written; use the native stage logs.") }
    foreach ($failure in $failures) { Write-RunLog "FAILED: $failure" }
    # Complete means the full matrix passed, not merely that every launched
    # process ended. A blocked group has unknown cardinality; never count it as zero tests.
    $complete = ($failures.Count -eq 0 -and $blocked.Count -eq 0 -and $skipped.Count -eq 0 -and -not $script:logFailed)
    Write-RunLog ("COVERAGE stages={0} passed_stages={1} failed_stages={2} failure_records={3} blocked_groups={4} skipped_tests={5} coverage_complete={6}" -f $stageNumber, ($stageNumber - $failedStages), $failedStages, $failures.Count, $blocked.Count, $skipped.Count, $complete.ToString().ToLowerInvariant())
    $coverageWritten = $true
    if ($failures.Count -gt 0) { throw "$($failures.Count) failure record(s); $failedStages failed stage(s), $($blocked.Count) blocked group(s); see FAILED/BLOCKED entries and native logs." }
    if ($script:logFailed) { throw "Summary log incomplete; native logs: $run" }
    if ($skipped.Count -gt 0) { Write-RunLog 'RESULT PASS (selected matrix; stress explicitly skipped)' }
    else { Write-RunLog 'RESULT PASS (full current test matrix)' }
} catch {
    if (-not $coverageWritten) {
        Write-RunLog "COVERAGE coverage_complete=false interrupted=true remaining_tests=unknown"
    }
    Write-RunLog ("RESULT FAIL: " + $_.Exception.Message)
    throw
} finally {
    Write-RunLog ("FINISH {0:o}" -f (Get-Date))
    Pop-Location
    Write-Host "Log: $log"
    # Also catch failure writing the final result/footer after the aggregate check.
    if ($script:logFailed) {
        Write-Host "RESULT FAIL: summary log incomplete. Native stage logs: $run" -ForegroundColor Red
        throw "Summary log incomplete. Native stage logs: $run"
    }
}
