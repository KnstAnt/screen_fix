[CmdletBinding()]
param([switch]$Collector, [switch]$CompareWake, [switch]$Native, [switch]$Wheel, [switch]$Sequence, [switch]$SequenceMulti, [string]$Log)
if ($Collector -and ($CompareWake -or $Wheel)) { throw "Use -Collector separately." }
if ($Collector) { $SequenceMulti = $true }
if ($CompareWake) { $Native = $true; $SequenceMulti = $true }
if ($SequenceMulti) { $Sequence = $true }
if ($Sequence -and $Wheel) { throw "Choose -Sequence or -Wheel." }
$ErrorActionPreference = 'Stop'
$logWriter = $null
function Write-R17Line([string]$Line) {
    if ($null -ne $logWriter) { $logWriter.WriteLine($Line) }
    Write-Output $Line
}
# Windows PowerShell wraps redirected native stderr in ErrorRecord.
# Preserve diagnostics as text and fail on Cargo's exit code.
function Invoke-R17Cargo([string[]]$CargoArguments) {
    Write-R17Line ("cargo " + ($CargoArguments -join ' '))
    # Resolve cargo.exe exactly as an ordinary invocation on PATH.
    $ErrorActionPreference = 'Continue'
    cargo.exe @CargoArguments 2>&1 | ForEach-Object { Write-R17Line ([string]$_) }
    $code = $LASTEXITCODE
    Write-R17Line "Cargo exit code $code"
    if ($code -ne 0) { throw "Cargo exited with code $code" }
}
Push-Location (Split-Path -Parent $PSScriptRoot)
$previous = $env:SCREEN_FIX_R17_PROBE_ROOT
$previousWake = $env:SCREEN_FIX_R17_COMPARE_WAKE
$previousCollector = $env:SCREEN_FIX_R17_COLLECTOR
try {
    $env:SCREEN_FIX_R17_COLLECTOR = $null
    if ($Collector) { $env:SCREEN_FIX_R17_COMPARE_WAKE = $null }
    if ($Log) {
        $path = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Log)
        $logWriter = [System.IO.StreamWriter]::new($path, $true, [System.Text.UTF8Encoding]::new($false))
        $logWriter.AutoFlush = $true
        Write-R17Line ("R17 started {0:O} Native={1} Sequence={2} Log={3}" -f (Get-Date), $Native, $Sequence, $path)
    }
    if ($Collector -and -not $Native) {
        Invoke-R17Cargo @('test','-p','screen-fix-native-observation','--release','--lib','--features','probe-raw-portions,probe-hook-backlog','--','r17_collector_','r17_device_replies_','--nocapture','--test-threads=1')
        Invoke-R17Cargo @('test','-p','screen-fix-core','--release','--lib','--features','dev-log','--','r17_collector_','r17_joint_origin_shipping_sequence','r17_pairing_pause_resume','--nocapture','--test-threads=1')
        return
    }
    if (-not $Native) {
        $filters = if ($Sequence) { @('r17_joint_origin_') }
                   elseif ($Wheel) { @('r17_joint_wheel_', 'r17_joint_prefix_') }
                   else { @('r17_joint_', 'r17_wait_', 'r17_raw_three_', 'r17_motion_click_progress', 'r17_motion_stream_transition_latency', 'r17_motion_cycle_transition_latency') }
        $filters = @($filters)
        Invoke-R17Cargo (@('test','-p','screen-fix-core','--release','--lib','--features','dev-log','--') + $filters + @('--nocapture','--test-threads=1'))
        return
    }
    $root = Join-Path (Get-Location).Path 'target\r17-joint'
    $build = Join-Path $root 'build'
    $feeds = @('periodic','event')
    if ($CompareWake) { $feeds = @('event'); $env:SCREEN_FIX_R17_COMPARE_WAKE = '1' }
    if ($Collector) {
        $feeds = @('current','raw','hooks','both')
        $env:SCREEN_FIX_R17_COLLECTOR = '1'
    }
    foreach ($feed in $feeds) {
        $options = @('build','--release','-p','screen-fix-input-helper','--target-dir',$build)
        if ($feed -eq 'periodic') { $options += @('--features','joint-input-probe') }
        if ($feed -eq 'raw') { $options += @('--features','probe-raw-portions') }
        if ($feed -eq 'hooks') { $options += @('--features','probe-hook-backlog') }
        if ($feed -eq 'both') { $options += @('--features','probe-raw-portions,probe-hook-backlog') }
        Invoke-R17Cargo $options
        $dest = Join-Path $root $feed
        New-Item -ItemType Directory -Force -Path $dest | Out-Null
        Copy-Item -LiteralPath (Join-Path $build 'release\screen-fix-input-helper.exe') -Destination $dest -Force
    }
    $env:SCREEN_FIX_R17_PROBE_ROOT = $root
    if ($Collector) { Write-R17Line 'Four live 12 s passes: current, raw, hooks, both. Move the mouse, tap Shift, click, scroll. No private input.' }
    else { Write-R17Line 'Two live 12 s passes. On a safe surface click and tap Shift for 3 s, then repeat during bursts of scrolling for 9 s. Avoid private input.' }
    $probe = if ($SequenceMulti) { 'r17_joint_sequence_multi_native_ipc' } elseif ($Sequence) { 'r17_joint_sequence_native_ipc' } elseif ($Wheel) { 'r17_joint_wheel_native_ipc' } else { 'r17_joint_native_ipc' }
    Invoke-R17Cargo @('test','-p','screen-fix-core','--release','--lib','--features','dev-log','--',$probe,'--ignored','--nocapture','--test-threads=1')
}
catch {
    if ($null -ne $logWriter) { $logWriter.WriteLine($_.ToString()) }
    throw
}
finally {
    $env:SCREEN_FIX_R17_COLLECTOR = $previousCollector
    $env:SCREEN_FIX_R17_COMPARE_WAKE = $previousWake
    $env:SCREEN_FIX_R17_PROBE_ROOT = $previous
    Pop-Location
    if ($null -ne $logWriter) { $logWriter.Dispose() }
}
