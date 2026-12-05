param([switch]$Stress, [int]$StageTimeoutSeconds = 900)
$ErrorActionPreference = 'Stop'
if ($StageTimeoutSeconds -lt 1) { throw 'StageTimeoutSeconds must be positive.' }
$project = Split-Path -Parent $PSScriptRoot
$run = Join-Path $project ('event-pipeline-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
$log = $run + '.log'
New-Item -ItemType Directory -Path $run | Out-Null
$failures = New-Object 'System.Collections.Generic.List[string]'
$skipped = New-Object 'System.Collections.Generic.List[string]'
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
function Invoke-CargoStage([string]$Name, [string]$Command, [switch]$ExactTest) {
    $script:stageNumber++
    $stageLog = Join-Path $run ('{0:D3}.log' -f $script:stageNumber)
    $stageCmd = Join-Path $run ('{0:D3}.cmd' -f $script:stageNumber)
    Write-RunLog ("BEGIN {0} {1:o}" -f $Name, (Get-Date))
    Write-RunLog $Command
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
    if ($failed) { $failures.Add("$Name (exit=$code, timeout=$timedOut)") }
    return [PSCustomObject]@{ Failed = $failed; Lines = $lines }
}
Push-Location $project
try {
    Write-RunLog ("START {0:o} PowerShell={1}" -f (Get-Date), $PSVersionTable.PSVersion)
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
        if ($listed.Failed) { continue }
        $names = @($listed.Lines | Where-Object { $_ -match '^([A-Za-z0-9_:]+): test$' } | ForEach-Object { $_.Substring(0, $_.Length - 6) })
        if ($names.Count -eq 0) { $failures.Add("No ignored tests discovered: $target"); continue }
        foreach ($name in $names) {
            if (-not $Stress -and ($name.EndsWith('::large_frame_stress_matrix') -or $name.EndsWith('::history_performance_stress_matrix'))) {
                $skipped.Add($name)
                Write-RunLog "SKIP $name (enable -Stress; minutes, about 1 GiB RAM and substantial disk writes)"
                continue
            }
            $null = Invoke-CargoStage $name ($target + ' ' + $name + ' -- --exact --ignored --nocapture --test-threads=1') -ExactTest
        }
    }
    if ($script:logFailed) { $failures.Add("Summary log was not completely written; use the native stage logs.") }
    foreach ($failure in $failures) { Write-RunLog "FAILED: $failure" }
    Write-RunLog ("COVERAGE stages={0} failures={1} skipped={2}" -f $stageNumber, $failures.Count, $skipped.Count)
    if ($failures.Count -gt 0) { throw "$($failures.Count) stage(s) failed; see all FAILED entries and native logs." }
    if ($script:logFailed) { throw "Summary log incomplete; native logs: $run" }
    if ($skipped.Count -gt 0) { Write-RunLog 'RESULT PASS (selected matrix; stress explicitly skipped)' }
    else { Write-RunLog 'RESULT PASS (full current test matrix)' }
} catch {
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
