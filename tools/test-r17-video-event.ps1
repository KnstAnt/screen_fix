[CmdletBinding()]
param([switch]$Stress, [string]$Log = 'r17-video-event.log')
$ErrorActionPreference = 'Stop'
function Write-VideoLog([string]$Line) {
    $writer.WriteLine($Line)
    Write-Host $Line
}
function Invoke-VideoTests([string[]]$Filters, [string[]]$Markers) {
    $arguments = @('test','-p','screen-fix-core','--release','--lib','--features','dev-log','--') + $Filters + @('--include-ignored','--nocapture','--test-threads=1')
    Write-VideoLog "cargo.exe $arguments"
    $output = [System.Text.StringBuilder]::new()
    $ErrorActionPreference = 'Continue'
    cargo.exe @arguments 2>&1 | ForEach-Object {
        $line = [string]$_
        Write-VideoLog $line
        [void]$output.AppendLine($line)
    }
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    Write-VideoLog "Cargo exit code $code"
    if ($code -ne 0) { throw "Cargo exited with code $code" }
    $report = $output.ToString()
    foreach ($item in ($Filters + $Markers + @('test result: ok.'))) {
        if (!$report.Contains($item)) { throw "Missing test or marker: $item" }
    }
    if ($Filters -contains 'e5_encoder_selected_and_forced_software') {
        if ($report -match 'phase=codec_events async=true submitted=[1-9][0-9]* turns=\d+ need_input=[1-9]\d* have_output=[1-9]\d* drain_complete=[1-9]\d*') {
            Write-VideoLog 'ASYNC_MF=covered'
        } else {
            Write-VideoLog 'ASYNC_MF=not_observed (check encoder selection)'
        }
    }
}
Push-Location (Split-Path -Parent $PSScriptRoot)
$writer = $null
try {
    $path = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Log)
    $writer = [System.IO.StreamWriter]::new($path, $false, [System.Text.UTF8Encoding]::new($false))
    $writer.AutoFlush = $true
    Get-Command cargo.exe -ErrorAction Stop | Out-Null
    Invoke-VideoTests -Filters @(
        'ordinary_closing_tests::','r17_video_event_open_slot_without_successor',
        'r17_codec_idle_slot_and_stop_deadlines','r17_codec_pending_picture_keeps_original_deadline',
        'r17_selection_elapsed_and_slot_end','r17_selection_stop_cutoff_and_availability',
        'r17_selection_pause_resume_format_and_future','r17_selection_format_same_admission',
        'r17_selection_wait_nonempty_and_control'
    ) -Markers @('phase=video_event_slot scope=synthetic fps=15 ', 'phase=video_event_slot scope=synthetic fps=30 ', 'phase=video_event_slot scope=synthetic fps=60 ')
    Invoke-VideoTests -Filters @(
        'r17_codec_idle_native_control','e5_encoder_selected_and_forced_software',
        'mf_nv12_pending_comparison','r17_selection_native_ready_to_input'
    ) -Markers @('phase=codec_idle scope=wall control=false','phase=codec_idle scope=wall control=true',
        'E5 encoder selected software=', 'E5 encoder forced software', 'phase=mf_sample_release','phase=video_native_h264')
    if ($Stress) {
        Invoke-VideoTests -Filters @('joint_capture_registration_4k_stress') -Markers @('PERF_JOINT_RESULT')
    }
    Write-VideoLog 'All requested groups passed.'
} catch {
    if ($writer) { Write-VideoLog "FAILED: $_" }
    throw
} finally {
    if ($writer) { $writer.Dispose(); Write-Host "Log: $path" }
    Pop-Location
}
