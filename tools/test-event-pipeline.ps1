param([switch]$Stress)
$ErrorActionPreference = 'Stop'
$project = Split-Path -Parent $PSScriptRoot
$log = Join-Path $project ('event-pipeline-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.log')

function Write-RunLog([string]$Line) {
    Add-Content -LiteralPath $log -Value $Line -Encoding UTF8
    Write-Host $Line
}
function Invoke-CargoStage([string]$Name, [string]$Command) {
    Write-RunLog ("BEGIN {0} {1:o}" -f $Name, (Get-Date))
    Write-RunLog $Command
    # Merge native stderr inside cmd, before PowerShell 5.1 can turn it into
    # NativeCommandError records. Commands below are fixed, not user input.
    & $env:ComSpec /d /s /c ($Command + ' 2>&1') | ForEach-Object { Write-RunLog ([string]$_) }
    $code = $LASTEXITCODE
    Write-RunLog ("END {0} exit={1} {2:o}" -f $Name, $code, (Get-Date))
    if ($code -ne 0) { throw "$Name failed (exit $code)." }
}
Push-Location $project
try {
    Write-RunLog ("START {0:o} PowerShell={1}" -f (Get-Date), $PSVersionTable.PSVersion)
    Invoke-CargoStage 'core without dev-log' 'cargo test -p screen-fix-core --release --lib -- --nocapture --test-threads=1'
    Invoke-CargoStage 'core with dev-log' 'cargo test -p screen-fix-core --release --lib --features dev-log -- --nocapture --test-threads=1'
    Invoke-CargoStage 'recorder build' 'cargo build --release -p screen-fix --features dev-log'
    Invoke-CargoStage 'E4 hardware' 'cargo test -p screen-fix-core --release --lib --features dev-log e4_ -- --ignored --nocapture --test-threads=1'
    Invoke-CargoStage 'E5 hardware' 'cargo test -p screen-fix-core --release --lib --features dev-log e5_ -- --ignored --nocapture --test-threads=1'
    Invoke-CargoStage 'selective event regression' 'cargo test -p screen-fix-core --release --lib --features dev-log high_rate_frames_without_events_lose_before_event_frames -- --ignored --nocapture --test-threads=1'
    if ($Stress) {
        Invoke-CargoStage 'stress matrix' 'cargo test -p screen-fix-core --release --lib --features dev-log large_frame_stress_matrix -- --ignored --nocapture --test-threads=1'
    }
    Write-RunLog 'RESULT PASS'
} catch {
    Write-RunLog ("RESULT FAIL: " + $_.Exception.Message)
    throw
} finally {
    Write-RunLog ("FINISH {0:o}" -f (Get-Date))
    Pop-Location
    Write-Host "Log: $log"
}
