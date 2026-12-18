param([switch]$Stress, [int]$StageTimeoutSeconds = 900, [switch]$CompareWake)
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
$incompleteStages = 0
$runId = Split-Path -Leaf $run
$originalRunId = $env:SCREEN_FIX_RUN_ID
$interrupted = $true
$passportComplete = $false
$logEncoding = [System.Text.UTF8Encoding]::new($true)

$startClockLine = '^\d+\.\d{6} t_us=\d+ \[session-controller\] session: phase Starting -> Recording opened=AdmissionBoundary \{ epoch: AdmissionEpoch\(\d+\), qpc: QpcTick\(-?\d+\), time: SessionTimeUs\(0\) \} qpc_frequency=[1-9]\d*$'
function ConvertTo-SafeCargoLine([string]$Line, [bool]$HashFixture = $false) {
    # Never retain arbitrary panic bodies, stderr, local source locations,
    # user names, compiler snippets, window metadata or clipboard/input payloads.
    if ($Line -cmatch '^\s*Running (?:unittests |tests[\\/]).*?[\\/]([A-Za-z0-9_-]+)\.exe\)\s*$') { return "TARGET $($Matches[1])" }
    if ($Line -cmatch '^\s*Doc-tests ([A-Za-z0-9_-]+)\s*$') { return "TARGET doc_$($Matches[1])" }
    if ($Line -cmatch '^error\[(E\d+)\]') { return "error[$($Matches[1])]: compilation" }
    if ($Line -cmatch '^error: could not compile ') { return 'error: could not compile target' }
    if ($Line -cmatch '^error: (test failed|process didn.t exit successfully|could not execute process|failed to run)') { return "error: $($Matches[1])" }
    if ($Line -cmatch '^([a-zA-Z0-9_:]+: test|\d+ tests?, \d+ benchmarks?|running \d+ tests?|NATIVE_EXIT=-?\d+|ok|FAILED|ignored)$') { return $Line }
    if ($Line -cmatch '^test result: (ok|FAILED)\. \d+ passed; \d+ failed; \d+ ignored; \d+ measured; \d+ filtered out;( finished in [0-9.]+s)?\s*$') { return $Line.TrimEnd() }
    $prefix = ''
    if ($Line -cmatch '^test ([A-Za-z0-9_:]+) \.\.\. (.*)$') {
        $prefix = "test $($Matches[1]) ... "
        $Line = $Matches[2]
        if ($Line -cmatch '^(ok|FAILED|ignored)(?:,.*)?$') { return $prefix + $Matches[1] }
    }
    if ($Line -cmatch $script:startClockLine) { return $prefix + $Line }
    if ($Line -cmatch '\] session: phase Starting -> Recording ') { return $prefix + 'PRIVATE_RECORD_OMITTED' }
    # Only the synthetic BLAKE3 fixture prints full digests. Keep the two
    # exact BGRA layouts and the fixed 8 frames x 3 colours per layout.
    if ($HashFixture -and (
        $Line -cmatch '^PERF_HASH_VECTOR (?:1920 1080|3840 2160) [0-7] [0-2] [0-9a-f]{64}\z' -or
        $Line -cmatch '^PERF_HASH_US,(?:1920,1080,8294400|3840,2160,33177600),96(?:,[0-9]+){4}\z'
    )) { return $prefix + $Line }
    # Retain the old hardware probes' measured fields. Strip pixel digests
    # and test colours even when the probe controls the window contents.
    if ($Line -cmatch '^E1 (generation=[01] source_100ns=-?\d+ close_us=\d+) pixels=[0-9a-f]+$') { return $prefix + 'E1 ' + $Matches[1] }
    if ($Line -cmatch '^E3 (generation=[01] image=\d+ source_100ns=-?\d+ receipt_qpc=-?\d+) expected_color=0x[0-9a-f]+$') { return $prefix + 'E3 ' + $Matches[1] }
    if ($Line -cmatch '^E1 completion=(Fence|InjectSignalFailure|InjectRegistrationFailure) elapsed_us=\d+ query=S_OK/TRUE$' -or
        $Line -cmatch '^E4 mode=[A-Za-z]+ (BEGIN|END \(resources released\)|teardown=wait (begin|done; releasing D3D resources)|elapsed_us=\d+ callback_since_prepare_us=\d+ route_wait_us=\d+ callbacks=\d+ fence=\d+ query=S_OK/TRUE pixels=OK)$' -or
        $Line -cmatch '^E4 readback: map_retries=\d+ map_elapsed_us=\d+$' -or
        $Line -cmatch '^E5 WGC readback: map_retries=\d+$' -or
        $Line -cmatch '^E5 encoder (selected software=(true|false)|forced software) size=\[\d+, \d+\] fps=\d+ pictures=\d+ (selection|encode)_ms=\d+$' -or
        $Line -cmatch '^E5 \d+x\d+: 20/20, original times and pixels, production PNG/journal, elapsed_ms=\d+$') { return $prefix + $Line }
    if ($Line -cmatch '^E1 (returned=\d+ generations=\d+ max_outstanding=\d+); ') { return $prefix + 'E1 ' + $Matches[1] }
    if ($Line -cmatch '^E3/E5 production handoff: events=(true|false); 16 controlled images, ') { return $prefix + 'E3/E5 events=' + $Matches[1] + ' images=16' }
    if ($Line -cmatch '^\d+\.\d+ t_us=[-0-9]+ \[[a-zA-Z0-9_:.() -]+\] owner_timing: window_us=\d+ origin_unix_us=\d+ format=n/total_us/max_us@monitor,epoch,item:plain,ok,error,unwind~begin_us,end_us(?: [a-z0-9_]+=\d+/\d+/\d+@\d+,\d+,\d+:\d+,\d+,\d+,\d+~-?\d+,\d+)+$') { return $prefix + $Line }
    if ($Line -match '^screen-fix: diagnostic (log .*failed|log could not be opened|writer could not start)') { return $prefix + 'screen-fix: diagnostic log write failed' }
    if ($Line -cmatch '^PERF_(?:CSV(?:_HEADER)?|PHASE_CSV(?:_HEADER)?|WORKLOAD|COUNTS|LOOP|NA|METRICS_END),' -or
            $Line -cmatch '^PERF_(?:GPU_(?:(?:MATRIX|MAP|NV12(?:_COPY)?)(?:_BEGIN)?|ROWS)|MF_(?:BEGIN|CONTRACT|INPUT|OWNERSHIP|HANDOFF|REUSE|PENDING|M6(?:_CONFIG|_ERROR)?|M7(?:_TIME)?)|FIFO|PAUSE|STOP|LAST|ORDER|EVIDENCE_LAYOUT|HISTORY_SEAL|EVIDENCE|ENV|JOINT(?:_FEED|_PNG_EXIT|_RESULT|_INPUT|_CODEC)?|PNG|REFERENCES|CORRECTION) ' -or
            $Line -cmatch '^(PERF (?:history=|history_diagnostics |phase=)|Starting (peak|sustained) |Stress complete;|mode,base_fps,|(?:peak|sustained),)' -or
            $Line -match '^\d+\.\d+ t_us=[-0-9]+ \[[a-zA-Z0-9_:.() -]+\] (?:evidence_io|evidence_seal|devlog|log_io|devlog_end|approval_repair|fifo|stop|stop_summary|manifest): ') {
        # In PERF_JOINT_FEED, "image" is exactly three timing counters.
        $check = if ($Line -cmatch '^PERF_JOINT_FEED ') { $Line -creplace '"image":\[\d+,\d+,\d+\]', '' } else { $Line }
        if ($Line -match '[\\/\x00-\x1f]' -or $check -match '"(?:title|path|text|image|executable|window_title)"\s*:') {
            return $prefix + 'PRIVATE_RECORD_OMITTED'
        }
        return $prefix + $Line
    }
    if ($Line -cmatch '^PERF[_ ]') { return $prefix + 'PRIVATE_RECORD_OMITTED' }
    if ($Line -cmatch '^\s*(left|right|expected|actual):\s*(-?\d+(?:\.\d+)?|true|false|None|Some\(-?\d+\))\s*$') {
        return $prefix + "ASSERT $($Matches[1])=$($Matches[2])"
    }
    if ($Line -match '^assertion .+ failed') { return $prefix + 'ASSERT reason=assertion_failed' }
    if ($Line -match '^thread .+ panicked at ') { return $prefix + 'PANIC reason=panic' }
    if ($prefix) { return $prefix }
}
function Get-CargoInventory([string[]]$Lines, $Gaps, [switch]$Executed, [switch]$Filtered) {
    $items = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::Ordinal)
    $targets = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $module = $null
    $pendingName = $null
    $total = 0
    foreach ($line in $Lines) {
        if ($line -cmatch '^TARGET ([a-zA-Z0-9_-]+)$') {
            if ($module) { $Gaps.Add("missing_summary/$module") }
            $module = $Matches[1]
            if (-not $targets.Add($module)) { $Gaps.Add("duplicate_target/$module") }
            $total = $passed = $failed = $ignored = 0
            $pendingName = $null
        } elseif (-not $Executed -and $line -cmatch '^(\d+) tests?, (\d+) benchmarks?$') {
            if (-not $module -or $total -ne [long]$Matches[1] -or $Matches[2] -ne '0') { $Gaps.Add("list_total/$module") }
            $module = $null
        } elseif ($Executed -and $line -cmatch '^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out;') {
            if (-not $module -or $passed -ne [long]$Matches[2] -or $failed -ne [long]$Matches[3] -or
                $ignored -ne [long]$Matches[4] -or $Matches[5] -ne '0' -or (-not $Filtered -and $Matches[6] -ne '0') -or $pendingName) {
                $Gaps.Add("execution_total/$module")
            }
            if ($Filtered) { Write-RunLog "FILTERED module=$module count=$($Matches[6]) reason=exact_name" }
            $module = $null
            $pendingName = $null
        } elseif ($Executed -and $line -cmatch '^test ([A-Za-z0-9_:]+) \.\.\. (.*)$') {
            if ($pendingName) { $Gaps.Add("missing_result/$pendingName") }
            $id = "$module/$($Matches[1])"
            $status = $Matches[2]
            if (-not $module -or $items.ContainsKey($id)) { $Gaps.Add("identity/$id") }
            $items[$id] = 'unknown'
            $pendingName = $id
            $total++
            if ($status -cin @('ok','FAILED','ignored')) {
                $items[$id] = $status
                $pendingName = $null
                switch -CaseSensitive ($status) { 'ok' { $passed++ } 'FAILED' { $failed++ } 'ignored' { $ignored++ } }
            }
        } elseif ($Executed -and $pendingName -and $line -cin @('ok','FAILED','ignored')) {
            $items[$pendingName] = $line
            $pendingName = $null
            switch -CaseSensitive ($line) { 'ok' { $passed++ } 'FAILED' { $failed++ } 'ignored' { $ignored++ } }
        } elseif (-not $Executed -and $line -cmatch '^([A-Za-z0-9_:]+): test$') {
            $id = "$module/$($Matches[1])"
            if (-not $module -or $items.ContainsKey($id)) { $Gaps.Add("identity/$id") }
            $items[$id] = 'listed'
            $total++
        }
    }
    if ($module) { $Gaps.Add("missing_summary/$module") }
    if (-not $targets.Count) { $Gaps.Add('missing_target') }
    return [PSCustomObject]@{ Items=$items; Targets=$targets }
}
function Compare-Workspace($Inventory, $Plan, $Gaps) {
    if ($null -eq $Plan) { $Gaps.Add('workspace_plan_missing'); return }
    foreach ($target in $Plan.All.Targets) {
        if (-not $Inventory.Targets.Contains($target)) { $Gaps.Add("target_missing/$target") }
    }
    foreach ($target in $Inventory.Targets) {
        if (-not $Plan.All.Targets.Contains($target)) { $Gaps.Add("target_extra/$target") }
    }
    foreach ($key in $Plan.All.Items.Keys) {
        if (-not $Inventory.Items.ContainsKey($key)) { $Gaps.Add("not_observed/$key"); continue }
        $status = $Inventory.Items[$key]
        if ($status -eq 'unknown' -or (($status -eq 'ignored') -ne $Plan.Ignored.Items.ContainsKey($key))) {
            $Gaps.Add("status/$key")
        }
    }
    foreach ($key in $Inventory.Items.Keys) {
        if (-not $Plan.All.Items.ContainsKey($key)) { $Gaps.Add("unexpected/$key") }
    }
}
function Write-RunLog([string]$Line) {
    # Avoid the PowerShell 5.1 content provider's append/read-stream path.
    # Native stage logs are independent; a summary-log error must not skip tests.
    try {
        [System.IO.File]::AppendAllText($log, $Line + [Environment]::NewLine, $logEncoding)
    } catch {
        if (-not $script:logFailed) {
            Write-Host "Summary log write failed. Continuing with native logs in $runId." -ForegroundColor Red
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
function Test-OrderMetrics([string[]]$Records, $Expected, $Corrections, $Gaps) {
    $expectedKeys = @($Expected -cmatch '^(history|png_(?:stable|late|idle|append|withdraw|epoch|history|1080|2160)|joint_png),')
    $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $historySorts = 0L
    $historyResolves = 0L
    foreach ($line in $Records -cmatch '^PERF_ORDER ') {
        try { $item = ConvertFrom-Json -InputObject $line.Substring(11) -ErrorAction Stop }
        catch { $Gaps.Add('orders/invalid_json'); continue }
        $key = "$($item.case),$($item.size),$($item.repeat)"
        if ($key -cnotin $expectedKeys -or -not $seen.Add($key)) { $Gaps.Add('orders/identity'); continue }
        Test-MetricFields $item @('size','repeat') $key $Gaps
        $m = $item.metrics
        $before = $Gaps.Count
        Test-MetricFields $m @('source_sorts','start_sorts','end_sorts','other_sorts','source_rows','sort_rows','merged_rows',
            'merge_passes','sort_files','sort_bytes','sort_us','resolved','empty_source','input_rows','output_rows',
            'resolve_files','resolve_bytes','start_reused','end_reused','end_shared','missing_bytes','errors') "$key/orders" $Gaps
        if ($Gaps.Count -gt $before) { continue }
        $sorts = $m.source_sorts + $m.start_sorts + $m.end_sorts + $m.other_sorts
        $resolves = $m.resolved + $m.empty_source
        if ($m.errors -or $m.missing_bytes) { $Gaps.Add("$key/order_error") }
        if ($m.resolved -ne ($m.start_sorts + $m.start_reused) -or
                $m.resolved -ne ($m.end_sorts + $m.end_reused + $m.end_shared)) { $Gaps.Add("$key/order_reuse") }
        if ($m.resolve_files -ne $m.resolved -or $m.sort_files -lt $sorts -or
                ($m.sort_rows -gt 0 -and $m.sort_bytes -eq 0) -or ($m.output_rows -gt 0 -and $m.resolve_bytes -eq 0) -or
                $m.source_rows -gt $m.sort_rows -or ($m.merge_passes -gt 0 -and $m.merged_rows -eq 0)) { $Gaps.Add("$key/order_volume") }
        if ($item.case -ceq 'history') {
            # Reference and live paths are both required. Only the durable
            # reference needs both sorts regardless of prior order.
            $historySorts += $sorts
            $historyResolves += $resolves
            $seal = @($Records -cmatch "^PERF_HISTORY_SEAL history=$($item.size) ")
            if ($m.source_sorts -ne 2 -or $m.resolved -ne 2 -or $m.start_sorts -lt 1 -or $m.end_sorts -lt 1 -or
                    $seal.Count -ne 1 -or $seal[0] -cnotmatch 'revision=(\d+) bytes=\d+ prefix_rows=(\d+) ' -or
                    $m.source_rows -ne ([long]$Matches[1] + [long]$Matches[2]) -or $m.input_rows -ne $m.source_rows) {
                $Gaps.Add("$key/order_reference")
            }
        } else {
            $correction = $Corrections[$key]
            if ($null -eq $correction -or $m.source_sorts -ne $correction.source_orders -or
                    $m.source_rows -ne $correction.source_rows -or $resolves -ne $correction.resolved_orders) {
                $Gaps.Add("$key/order_dispatch")
            }
        }
        foreach ($metric in 'order_sort','order_resolve') {
            $count = if ($metric -eq 'order_sort') { $sorts } else { $resolves }
            $rows = @($Records -cmatch "^PERF_CSV,$key,$metric,")
            if ($count -eq 0) {
                if ($rows.Count) { $Gaps.Add("$key/$metric/unexpected") }
            } elseif ($rows.Count -ne 1 -or $rows[0] -cnotmatch "^PERF_CSV,$key,$metric,$count(,\d+){4}$") {
                $Gaps.Add("$key/$metric/count")
            }
        }
    }
    foreach ($key in $expectedKeys) { if (-not $seen.Contains($key)) { $Gaps.Add("$key/orders_missing") } }
    if ($expectedKeys -cmatch '^history,') {
        $sortLog = @($Records -cmatch 'approval_repair: action=sort kind=(source|resolved-start|resolved-end) rows=\d+ merged_rows=\d+ passes=\d+ temporary_files=[1-9]\d* temporary_bytes=Some\(\d+\) sort_us=\d+ elapsed_us=\d+$')
        $resolveLog = @($Records -cmatch 'approval_repair: action=resolve revision=\d+ input_rows=\d+ output_rows=\d+ temporary_files=1 temporary_bytes=Some\(\d+\) start_reused=(true|false) end_reused=(true|false) end_shared=(true|false)$')
        if ($sortLog.Count -ne $historySorts) { $Gaps.Add('orders/sort_log') }
        if ($resolveLog.Count -ne $historyResolves) { $Gaps.Add('orders/resolve_log') }
    }
}
function Test-PhaseRows([string[]]$Records, $Expected, $Gaps) {
    $rows = @{}
    $parts = @{}
    $ends = @{}
    $unique = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($line in $Records -cmatch '^PERF_(?:CSV|PHASE_CSV|METRICS_END),') {
        if ($line -cmatch '^PERF_METRICS_END,([a-z0-9_]+,\d+,\d+),total_rows=(\d+),phase_rows=(\d+),samples=(\d+)$') {
            $key = $Matches[1]
            if ($ends.ContainsKey($key) -or $key -cnotin $Expected) { $Gaps.Add("end_identity/$key") }
            $ends[$key] = @([long]$Matches[2],[long]$Matches[3],[long]$Matches[4])
            continue
        }
        if ($line -cnotmatch '^PERF_(CSV|PHASE_CSV),([a-z0-9_]+,\d+,\d+),(?:((?:initial|update|steady)),)?([a-z0-9_]+),([1-9]\d*),(\d+),(\d+),(\d+),(\d+)$') {
            $Gaps.Add('malformed_phase_row')
            continue
        }
        $key = $Matches[2]
        $phase = $Matches[3]
        $metric = $Matches[4]
        if ($key -cnotin $Expected -or (($Matches[1] -eq 'CSV') -ne (-not $phase)) -or
                -not $unique.Add("$key/$phase/$metric")) { $Gaps.Add("phase_identity/$key/$metric") }
        $n = [long]$Matches[5]
        $us = [decimal]$Matches[6]
        if ([decimal]$Matches[7] -gt [decimal]$Matches[8] -or [decimal]$Matches[8] -gt [decimal]$Matches[9] -or
                [decimal]$Matches[9] -gt $us) { $Gaps.Add("quantiles/$key/$metric") }
        if (-not $rows.ContainsKey($key)) { $rows[$key] = @(0L,0L,0L) }
        $id = "$key/$metric"
        if (-not $parts.ContainsKey($id)) { $parts[$id] = @(0L,[decimal]0,0L,[decimal]0) }
        if ($phase) {
            $rows[$key][1]++
            $parts[$id][2] += $n
            $parts[$id][3] += $us
        } else {
            $rows[$key][0]++
            $rows[$key][2] += $n
            $parts[$id][0] += $n
            $parts[$id][1] += $us
        }
    }
    foreach ($key in $Expected) {
        if (-not $ends.ContainsKey($key)) { $Gaps.Add("$key/metrics_end"); continue }
        if (-not $rows.ContainsKey($key) -or ($rows[$key] -join ',') -cne ($ends[$key] -join ',')) { $Gaps.Add("$key/metrics_count") }
    }
    foreach ($id in $parts.Keys) {
        $p = $parts[$id]
        if (($id -cmatch '^png_(?:stable|late|idle|append|withdraw|epoch|history|1080|2160),' -or $p[2]) -and ($p[0] -ne $p[2] -or $p[1] -ne $p[3])) {
            $Gaps.Add("$id/phase_sum")
        }
    }
}
function Test-MetricFields($Object, [string[]]$Fields, [string]$Label, $Gaps) {
    foreach ($field in $Fields) {
        $value = $Object.$field
        if (($value -isnot [int] -and $value -isnot [long]) -or $value -lt 0) { $Gaps.Add("$Label/$field") }
    }
}

function Test-PngPrefixMetrics($Metrics, [string]$Label, $Gaps) {
    $before = $Gaps.Count
    Test-MetricFields $Metrics @('provenance_opens','evidence_opens','prefix_hits','prefix_captures','prefix_fallbacks','prefix_us','checked') $Label $Gaps
    if ($Gaps.Count -ne $before) { return }
    if ($Metrics.provenance_opens -gt 1 -or $Metrics.evidence_opens -gt 1 -or
        ($Metrics.checked -gt 0 -and $Metrics.provenance_opens -ne 1) -or
        ($Metrics.prefix_hits -gt 0 -and $Metrics.evidence_opens -ne 1)) {
        $Gaps.Add("$Label/reader_opens")
    }
    $fallbackCaptures = $Metrics.checked - $Metrics.prefix_captures
    if ($Metrics.prefix_hits -gt $Metrics.prefix_captures -or $Metrics.prefix_fallbacks -gt $fallbackCaptures -or
        (($Metrics.prefix_hits -eq 0) -ne ($Metrics.prefix_captures -eq 0)) -or
        (($Metrics.prefix_fallbacks -eq 0) -ne ($fallbackCaptures -eq 0))) {
        $Gaps.Add("$Label/prefix_counts")
    }
}

# Test outcome comes from the process and libtest. Completeness comes from
# the saved evidence, including the native footer even on an assertion failure.
function Get-StageAssessment([string]$Name, [string[]]$Lines, $Code, [bool]$TimedOut,
        [bool]$ExactTest, [bool]$WriteFailed, [bool]$ReadFailed, [string]$ExpectedRun = $env:SCREEN_FIX_RUN_ID, [string]$ExpectedModule = '') {
    $reason = 'none'
    if ($TimedOut) { $reason = 'timeout' }
    elseif ($null -eq $Code) { $reason = 'missing_exit_code' }
    elseif ($Code -ne 0) {
        $reason = 'nonzero_exit'
        if ($Lines -match '^error\[E[0-9]+\]:|^error: could not compile ') { $reason = 'compilation' }
    } elseif ($ExactTest -and -not ($Lines -match '^test result: ok\. 1 passed; 0 failed;')) {
        $reason = 'expected_single_test_result_missing'
    }
    $gaps = New-Object 'System.Collections.Generic.List[string]'
    if ($TimedOut) { $gaps.Add('timeout') }
    if ($ReadFailed) { $gaps.Add('native_log_unreadable') }
    if ($WriteFailed) { $gaps.Add('summary_write_failed') }
    if ($null -eq $Code -or @($Lines -match '^NATIVE_EXIT=-?\d+$').Count -ne 1 -or
            $Lines[-1] -ne "NATIVE_EXIT=$Code") { $gaps.Add('invalid_exit_footer') }
    if ($ExactTest -and -not ($Lines -match '^test result: (ok|FAILED)\. (1 passed; 0 failed|0 passed; 1 failed);')) {
        $gaps.Add('missing_test_summary')
    }
    if ($Lines -match 'screen-fix: diagnostic (log .*failed|log could not be opened|writer could not start)|\bfailed_lines=[1-9]') { $gaps.Add('log_io_error') }
    if ($Lines -match '\blost_lines=[1-9]') { $gaps.Add('lost_lines') }
    # With --nocapture, libtest may prepend "test module::name ... ".
    if ($ExactTest) {
        $testName = $Name -replace ' without dev-log$', ''
        $testPattern = '^test ' + [regex]::Escape($testName) + ' \.\.\.'
        if (@($Lines -cmatch $testPattern).Count -ne 1) { $gaps.Add('test_identity') }
    }
    if ($Name -like 'workspace *' -and -not ($Lines -match '^test result: (ok|FAILED)\. ')) { $gaps.Add('missing_workspace_summary') }
    $inventory = $null
    $last = 'unavailable'
    try {
    if ($ExactTest -and $ExpectedModule) {
        $inventory = Get-CargoInventory $Lines $gaps -Executed -Filtered
        $ids = @($inventory.Items.Keys)
        if ($ids.Count -ne 1 -or $inventory.Targets.Count -ne 1 -or
                $ids[0] -cnotmatch ('^' + [regex]::Escape($ExpectedModule) + '-[a-f0-9]+/' + [regex]::Escape($testName) + '$') -or
                $inventory.Items[$ids[0]] -cnotin @('ok','FAILED')) { $gaps.Add('test_identity') }
    }
    if ($Name -like 'discover *') {
        $inventory = Get-CargoInventory $Lines $gaps
        if ($Name -like 'discover ignored:*' -and ($inventory.Targets.Count -ne 1 -or
                @($inventory.Targets)[0] -cnotmatch ('^' + [regex]::Escape($ExpectedModule) + '-[a-f0-9]+$'))) {
            $gaps.Add('target_identity')
        }
        if ($Name -like 'discover workspace *' -and -not $inventory.Items.Count) { $gaps.Add('empty_workspace') }
    }
    if ($Name -like 'workspace *') {
        $inventory = Get-CargoInventory $Lines $gaps -Executed
        Compare-Workspace $inventory $script:workspacePlan $gaps
    }
    if ($Lines -match 'PRIVATE_RECORD_OMITTED|TRUNCATED_LINE|COLLECTION_ERROR') { $gaps.Add('missing_native_record') }
    $records = @($Lines -replace '^test [a-zA-Z0-9_:]+ \.\.\. ', '')
    if ($ExactTest -and ($Name.EndsWith('::gpu_nv12_map_comparison') -or $Name.EndsWith('::gpu_nv12_copy_comparison'))) {
        $copying = $Name.EndsWith('::gpu_nv12_copy_comparison')
        $prefix = if ($copying) { '^PERF_GPU_NV12_COPY ' } else { '^PERF_GPU_NV12 ' }
        $variants = if ($copying) { @('C1','C2','C3','C4') } else { @('T1','T2') }
        $inputs = @($records -cmatch $prefix | ForEach-Object { ($_ -creplace $prefix, '') | ConvertFrom-Json })
        if ($inputs.Count -ne (4 * $variants.Count)) { $gaps.Add('nv12_count') }
        foreach ($width in @(1920,3840)) {
            foreach ($queued in @($false,$true)) {
                foreach ($variant in $variants) {
                    $rows = @($inputs | Where-Object { $_.width -eq $width -and $_.queued -eq $queued -and $_.case -ceq $variant })
                    if ($rows.Count -ne 1 -or $rows[0].verified -ne 128 -or $rows[0].native -ne (-not $copying) -or
                        $rows[0].total_us.n -ne 128 -or $rows[0].ready_to_input_us.n -ne 128 -or
                        ($queued -and $rows[0].ready_to_queue_us.n -ne 128) -or
                        $rows[0].busy -ne ($rows[0].immediate + $rows[0].rearmed)) {
                        $gaps.Add("nv12/$width/$queued/$variant")
                    } elseif ($copying) {
                        $r = $rows[0]
                        $usesVec = $variant -in @('C1','C2')
                        if ($r.pitch -lt $width -or $r.chunks -lt 1 -or $r.alloc_ns.n -ne 128 -or
                            $r.rows_ns.n -ne 128 -or $r.pack_ns.n -ne 128 -or
                            ($usesVec -and $r.vec_to_arc_ns.n -ne 128) -or
                            (-not $usesVec -and $null -ne $r.vec_to_arc_ns)) {
                            $gaps.Add("nv12_copy/$width/$queued/$variant")
                        }
                    }
                }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::gpu_map_comparison')) {
        $mapRows = @($records -cmatch '^PERF_GPU_MAP ' | ForEach-Object { ($_ -creplace '^PERF_GPU_MAP ', '') | ConvertFrom-Json })
        if ($mapRows.Count -ne 16) { $gaps.Add('gpu_map_count') }
        foreach ($layout in @('thumb','bgra4k')) {
            foreach ($variant in 1..8) {
                $rows = @($mapRows | Where-Object { $_.layout -ceq $layout -and $_.case -ceq "T$variant" })
                if ($rows.Count -ne 1 -or $rows[0].verified -ne 128 -or
                    $rows[0].map1_ns.n -ne 128 -or $rows[0].total_ns.n -ne 128 -or
                    $rows[0].ready_to_map_ns.n -ne 128 -or $rows[0].prepare_ns.n -ne (128 + $rows[0].rearmed)) {
                    $gaps.Add("gpu_map/$layout/T$variant")
                }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::gpu_stage_stress_matrix')) {
        $matrix = @($records -cmatch '^PERF_GPU_MATRIX ' | ForEach-Object { $_.Substring(16) | ConvertFrom-Json })
        $copies = @($records -cmatch '^PERF_GPU_ROWS ' | ForEach-Object { $_.Substring(14) | ConvertFrom-Json })
        if ($matrix.Count -ne 12 -or $copies.Count -ne 2) { $gaps.Add('gpu_matrix_count') }
        foreach ($rate in @(30,60)) {
            foreach ($variant in @('Native','Video','Thumbnail','Full','FullNoQueries','Contended')) {
                $rows = @($matrix | Where-Object { $_.fps -eq $rate -and $_.case -ceq $variant })
                if ($rows.Count -ne 1 -or $rows[0].first.service_us.n -lt 1 -or
                    $null -eq $rows[0].maps.still.busy -or $null -eq $rows[0].maps.thumbnail.busy -or
                    $rows[0].maps.skip_queries -ne ($variant -ceq 'FullNoQueries') -or
                    ($variant -ceq 'FullNoQueries' -and $rows[0].maps.query_pairs -ne 0)) { $gaps.Add("gpu_matrix/$rate/$variant") }
            }
            $rows = @($copies | Where-Object { $_.fps -eq $rate })
            if ($rows.Count -ne 1 -or $rows[0].rows_us.n -ne 32 -or
                ($rows[0].pitch -eq $rows[0].row_bytes -and $rows[0].packed_us.n -ne 32)) { $gaps.Add("gpu_rows/$rate") }
        }
    }
    if ($Name -like 'workspace *') {
        # The Windows workspace runs these unit tests in both configurations.
        $pauseTests = @{
            'context::frame_policy::tests::retired_visit_cannot_reopen_an_old_capture' = 'visit'
            'still_rows::tests::visit_cut_reaches_a_completed_half_behind_an_earlier_row' = 'visit_row'
            'still_png::burst_tests::detached_png_keeps_pixels_until_drop_and_closed_ingress_cannot_publish' = 'png_detach'
            'controller::environment::desktop_burst_keeps_only_the_surviving_reason_fifo' = 'burst'
            'controller::environment::power_loss_keeps_first_deadline_and_only_survivors' = 'power_loss'
            'controller::environment::late_power_reader_keeps_original_deadline_and_unknown_resume' = 'power_late'
            'controller::environment::normal_lock_pair_reaches_stop_in_original_order' = 'lock_pair'
            'controller::environment::repeated_sleep_keeps_first_deadline_and_latest_marks' = 'power'
            'controller::environment::full_reason_queue_keeps_surviving_transitions_in_order' = 'queue'
            'context::tests::late_window_overflow_preserves_a_closed_interval_after_resume' = 'late'
            'context::tests::only_a_wholly_paused_loss_span_contributes_to_resume' = 'extent'
            'context::tests::paused_loss_count_is_decided_before_combining_notification_sources' = 'merged'
            'context::tests::paused_stop_excludes_only_sources_entirely_after_the_stop' = 'stop'
        }
        foreach ($test in $pauseTests.Keys) {
            $pattern = '^test platform::windows::' + [regex]::Escape($test) + ' \.\.\. (?!ignored)'
            if (@($Lines -cmatch $pattern).Count -ne 1) { $gaps.Add("pause_test/$test") }
        }
        # A missing original edge is expected when its FIFO entry was evicted.
        # Validate diagnostic completeness separately from the survivor tests.
        foreach ($case in @('lock','unlock','pair','sleep')) {
            $pattern = "^PERF_PAUSE burst case=$case expected=\d+ source=\d+ applied=\d+ pending=\d+ opened=-?\d+ latest=-?\d+ edge=(None|Some\(-?\d+\)) cutoff=-?\d+ stopped=-?\d+ ordered=(true|false)$"
            if (@($records -cmatch $pattern).Count -ne 1) { $gaps.Add("pause/burst/$case") }
        }
        foreach ($cycle in 1,2) {
            $pattern = "^PERF_PAUSE power sequence=$cycle suspend=(None|Some\(-?\d+\)) resume=(None|Some\(-?\d+\)) first_deadline=(true|false)$"
            if (@($records -cmatch $pattern).Count -ne 1) { $gaps.Add("pause/power/$cycle") }
        }
        $pauseRows = @{
            'power_loss capacity=10 sequence=6 missing_first=true first_preserved=true' = 1
            'power_late expired=true unknown_resume=true receivers=4' = 1
            'lock_pair accepted=2 duplicate=0 first_cutoff=true' = 1
            'visit before=true at=false later=false' = 1
            'visit_row before_removed=true seen_retained=true' = 1
            'png_detach released=true closed_pending=true closed_new=true' = 1
            'published_use source=ordinary pressure=false removed=true retained=true' = 1
            'published_use source=ordinary pressure=true removed=true retained=true' = 1
            'published_use source=elevated pressure=false removed=true retained=true' = 1
            'published_use source=elevated pressure=true removed=true retained=true' = 1
            'queue capacity=2 active=Some(true) observed=Some(10) depth=2' = 1
            'late source=Some([15, 25]) count=Some(3) opening=30 received=40' = 1
            'extent first=9 last=12 count=5 expected=0 actual=0' = 1
            'extent first=10 last=19 count=5 expected=5 actual=5' = 1
            'extent first=11 last=20 count=5 expected=0 actual=0' = 1
            'extent first=9 last=21 count=5 expected=0 actual=0' = 1
            'extent first=20 last=22 count=5 expected=0 actual=0' = 1
            'merged first=10 last=20 count=6 suppressed=5' = 2
            'stop gap=Some((19, 21, 3)) suppressed=1' = 3
            'journal stop=false flush_first=false known=3 gaps=1 dropped=7' = 1
            'journal stop=false flush_first=true known=3 gaps=2 dropped=7' = 1
            'journal stop=true flush_first=false known=3 gaps=1 dropped=5' = 1
        }
        foreach ($row in $pauseRows.Keys) {
            if (@($records -ceq "PERF_PAUSE $row").Count -ne $pauseRows[$row]) { $gaps.Add("pause/$row") }
        }
        foreach ($test in @(
            'repair::tests::overflow_cleanup_uses_both_row_versions_and_keeps_shared_bytes',
            'repair::tests::observer_minimum_uses_fixed_stop_and_full_qpc_second',
            'controller::worker::repair_publication_tests::correction_owners_share_start_even_when_final_report_disconnects',
            'controller::worker::repair_publication_tests::complete_requires_the_final_repair_receipt_and_keeps_shutdown_bound',
            'controller::media::tests::stopped_controller_can_release_a_delayed_owner_without_releasing_the_attempt'
        )) {
            $pattern = '^test platform::windows::' + [regex]::Escape($test) + ' \.\.\. (?!ignored)'
            if (@($Lines -cmatch $pattern).Count -ne 1) { $gaps.Add("stop_test/$test") }
        }
        foreach ($test in @(
            'live_repair::tests::png_equal_starts_keep_distinct_ends_and_individual_withdrawals',
            'live_repair::tests::withdrawal_age_limit_applies_before_the_first_sweep',
            'live_repair::tests::withdrawal_survives_missing_inventory_until_sealed_repair',
            'live_repair::tests::withdrawal_fifo_pressure_preserves_the_sealed_capture_decision',
            'live_repair::tests::late_png_correction_agrees_with_the_sealed_capture_decision',
            'live_repair::tests::png_epoch_arrival_revisits_pending_without_treating_registration_as_permission',
            'video::frames::packet_contract_tests::queued_repeat_across_rotation_is_withdrawn_in_both_segments',
            'repair::tests::current_stills_rewrite_keeps_a_shared_seen_file_and_the_following_append',
            'repair::tests::closed_segment_is_rechecked_against_changed_final_evidence',
            'repair::tests::final_install_preserves_shared_digest_and_removes_revoked_pending_copy',
            'repair::tests::closed_image_inventory_keeps_only_files_named_by_either_reference_column'
        )) {
            $pattern = '^test platform::windows::' + [regex]::Escape($test) + ' \.\.\. (?!ignored)'
            if (@($Lines -cmatch $pattern).Count -ne 1) { $gaps.Add("correction_test/$test") }
        }
        foreach ($row in @(
            'withdrawal_fifo pressure=0 inventory=true prefix=true direct=true sealed_before=false sealed_seen=true',
            'withdrawal_fifo pressure=1 inventory=false prefix=false direct=true sealed_before=false sealed_seen=true',
            'withdrawal_fifo pressure=2 inventory=false prefix=false direct=false sealed_before=false sealed_seen=true',
            'withdrawal_age age_us=60000001 expected=false actual=false',
            'withdrawal_age age_us=60000000 expected=true actual=true',
            'png_equal_start id=1 expected=false actual=false',
            'png_equal_start id=2 expected=false actual=false',
            'png_equal_start id=3 expected=true actual=true',
            'png_repeated expected=2 actual=2 shared=true',
            'rotation_repeat slot=0 expected=true actual=true',
            'rotation_repeat slot=1 expected=true actual=true',
            'rotation_repeat slot=2 expected=false actual=false'
        )) {
            if (@($records -ceq "PERF_LAST phase=$row").Count -ne 1) { $gaps.Add("correction/$row") }
        }
        if (@($Lines -cmatch '^test platform::windows::live_repair::tests::png_mixed_fences_keep_the_domain_of_each_admission \.\.\. (?!ignored)').Count -ne 1 -or
            @($records -ceq 'PERF_LAST phase=png_domains expected_pending=true exact_pending=true evaluated=7 cursor=7').Count -ne 1) {
            $gaps.Add('png/domains')
        }
        foreach ($sequence in 1..7) {
            $expected = if ($sequence -eq 4) { 'true' } else { 'false' }
            if (@($records -ceq "PERF_LAST phase=png_domain_capture sequence=$sequence expected=$expected actual=$expected delivered=$expected").Count -ne 1) {
                $gaps.Add("png/domain/$sequence")
            }
        }
        if (@($Lines -cmatch '^test package::revocation::repair_tests::accepted_history_equivalence_uses_domains_and_runs_not_revision \.\.\. (?!ignored)').Count -ne 1) {
            $gaps.Add('stop_test/comparison')
        }
        foreach ($sample in 'comparison provisional=1 sealed=1 expected=false actual=false',
                'comparison provisional=1 sealed=2 expected=false actual=false',
                'comparison provisional=1 sealed=3 expected=true actual=true',
                'damaged provisional=1 sealed=6 expected=error actual=error') {
            if (@($records -cmatch "^PERF_STOP $sample elapsed_us=\d+$").Count -ne 1) { $gaps.Add("stop/$sample") }
        }
        if (@($Lines -cmatch '^test package::owner::final_cleanup_tests::final_owner_removes_only_unreferenced_video_before_complete \.\.\. (?!ignored)').Count -ne 1) {
            $gaps.Add('stop_test/manifest')
        }
        if (@($Lines -cmatch '^test package::owner::final_cleanup_tests::failed_replacement_after_authorization_preserves_incomplete_manifest \.\.\. (?!ignored)').Count -ne 1) {
            $gaps.Add('stop_test/manifest-replace-failure')
        }
        foreach ($row in @(
            'correction_clock start=7000000000000 hz=10000000 early_us=-1 early_100ns=-10 resume_us=1000000 report=disconnected',
            'correction_clock start=420000 hz=1000000 early_us=-1 early_100ns=-10 resume_us=1000000 report=disconnected',
            'png shared=true pending=false',
            'manifest authorized=true disposition=Recorded',
            'observer stop=10000000 now=13579544 frequency=3579545 elapsed=false',
            'observer stop=10000000 now=13579545 frequency=3579545 elapsed=true',
            'preliminary shutdown=false authorized=false',
            'preliminary shutdown=true authorized=false',
            'final shutdown=false verified=Some(17) authorized=true',
            'final shutdown=true verified=Some(17) authorized=false',
            'delayed_owner held=true',
            'delayed_owner reacquired=true'
        )) {
            if (@($records -ceq "PERF_STOP $row").Count -ne 1) { $gaps.Add("stop/$row") }
        }
        if (@($records -cmatch '^PERF_STOP delayed_times detach_us=\d+ owner_body_end_us=\d+ claim_us=\d+$').Count -ne 1) {
            $gaps.Add('stop_test/delayed-times')
        }
        foreach ($case in 'raw_bursts_preserve_fifo_and_prefix_boundaries','evidence_tail_yields_to_stills_in_the_same_group',
                'evidence_fifo_drops_oldest_without_failing_the_sender',
                'displaced_prefix_closes_its_reply_and_preserves_surviving_appends','durable_reply_cannot_evict_evidence_from_full_input') {
            if (@($Lines -cmatch "^test package::revocation::journal::tests::$case \.\.\. (?!ignored)").Count -ne 1) {
                $gaps.Add("evidence_test/$case")
            }
        }
        $bursts = @($records -cmatch '^PERF_FIFO evidence ')
        if ($bursts.Count -ne 16) { $gaps.Add('evidence_bursts') }
        foreach ($n in 255,256,257,1000,5000,9999,10000,10001) {
            $visits = [Math]::Ceiling([Math]::Min(10000,$n) / 256.0)
            $stop = if ($n -ge 1000) { 'true' } else { 'false' }
            foreach ($mixed in 'false','true') {
                $prefixes = 0
                if ($mixed -eq 'true') {
                    # Prefix at 0, either side of every 256 boundary and last.
                    $prefixes = [Math]::Ceiling($n / 256.0) + [Math]::Floor($n / 256.0)
                    if ((($n - 1) % 256) -notin @(0,255)) { $prefixes++ }
                }
                $rows = [Math]::Min(10000,$n) - $prefixes
                $lost = if ($n -gt 10000 -and $mixed -eq 'false') { 'true' } else { 'false' }
                if ($n -gt 10000 -and $mixed -eq 'true') { $rows++ }
                $row = "PERF_FIFO evidence n=$n mixed=$mixed visits=$visits rows=$rows prefixes=$prefixes displaced_data=$lost failed=false stop=$stop"
                if (@($bursts -ceq $row).Count -ne 1) { $gaps.Add("evidence_burst/$n/$mixed") }
            }
        }
        $fifoTests = @('receiver_close_releases_pending_and_rejects_later_operations_without_return',
            'concurrent_producers_keep_finite_tail_and_reconcile_losses')
        $fifoRows = @('close capacity=10 attempts=3 received=0 evicted=0 disconnected=3 depth=0',
            'concurrent capacity=10 attempts=2000 received=10 evicted=1990 disconnected=0 depth=0')
        if ($Name -eq 'workspace with dev-log') {
            $fifoTests += 'overflow_times_cover_two_successive_replacements'
            if (@($Lines -cmatch '^test devlog::sink::writer_uses_original_ticks_and_requires_its_start_line \.\.\. (?!ignored)').Count -ne 1) {
                $gaps.Add('devlog_clock_test')
            }
            foreach ($case in 'package::journal::tests::capture_health_accepts_ordinary_and_video_reports_after_drains',
                    'package::journal::tests::health_close_keeps_survivors_and_refuses_subsequent_reports',
                    'uia_commits::pressure_tests::deferred_batches_retain_latest_commits_and_each_cause_count_and_receipt_bounds',
                    'platform::windows::input_helper::resume_during_intake_leaves_records_in_ipc',
                    'platform::windows::context::ime::queued_focus_changes_keep_the_latest_request_and_ignore_old_replies',
                    'platform::windows::context::uia::stale_focus_burst_leaves_the_current_request_eligible') {
                if (@($Lines -cmatch "^test $case \.\.\. (?!ignored)").Count -ne 1) { $gaps.Add("fifo_test/$case") }
            }
            foreach ($channel in 'ime','uia') {
                if (@($records -cmatch "^PERF_FIFO $channel capacity=10 initial=0 depth=10 peak=10 operation=Focus attempts=11 accepted=11 received=0 replaced=1 merged=0 closed=0 replaced_max_us=Some\(\d+\)$").Count -ne 1) { $gaps.Add("fifo/$channel") }
            }
            $fifoRows += 'input_ipc capacity=2048 unread=2 local=0'
            foreach ($offered in 10,100,10000) {
                $replaced = $offered - 4
                $commit = "^PERF_FIFO uia_commit capacity=4 initial=0 depth=0 peak=4 attempts=$offered accepted=$offered received=4 replaced=$replaced merged=0 closed=0 received_max_us=Some\(\d+\) replaced_max_us=Some\(\d+\)$"
                if (@($records -cmatch $commit).Count -ne 1) { $gaps.Add("fifo/uia_commit/$offered") }
            }
            $fifoRows += @('close_detail accepted=2 closed=1 abandoned=2',
                'operation kind=first attempts=1 accepted=1 received=0 replaced=1 merged=0',
                'operation kind=second attempts=1 accepted=1 received=0 replaced=1 merged=0',
                'operation kind=batch attempts=1 accepted=1 received=1 replaced=0 merged=0')
            $mixed = '^PERF_FIFO mixed capacity=1 initial=0 depth=0 peak=1 attempts=3 accepted=3 received=1 replaced=2 merged=0 closed=0 abandoned=0 received_max_us=Some\(\d+\) replaced_max_us=Some\(\d+\) merged_max_us=None$'
            if (@($records -cmatch $mixed).Count -ne 1) { $gaps.Add('fifo/mixed') }
        }
        foreach ($test in $fifoTests) {
            if (@($Lines -cmatch "^test fifo::tests::$test \.\.\. (?!ignored)").Count -ne 1) { $gaps.Add("fifo_test/$test") }
        }
        foreach ($row in $fifoRows) {
            if (@($records -ceq "PERF_FIFO $row").Count -ne 1) { $gaps.Add("fifo/$row") }
        }
    }
    foreach ($line in $records) {
        if ($line -match '^(E4 mode=[A-Za-z]+ (?:BEGIN|END|teardown=wait (?:begin|done))|E[1345] (?:generation=[01]|readback|encoder|completion=\w+)|PERF phase=\w+ history=\d+|PERF_PHASE_CSV,\w+,\d+,\d+,\w+,\w+|PERF_CSV,\w+,\d+,\d+,\w+|PERF_JOINT\w*|PERF_FIFO \w+|PERF_STOP \w+|PERF_PAUSE \w+|Starting (peak|sustained)|PERF_LAST phase=\w+)') {
            $last = $Matches[1]
        }
    }
    # Isolated Stop tests exercise individual phases. Only a recording
    # attempt can have a controller result and the writer's Stop summary.
    if ($records -cmatch 'stop_summary: |stop: phase=(record_begin|controller_return|result_sent) ') {
        $starts = @($records -cmatch $script:startClockLine)
        $admitted = $records -cmatch 'stop: phase=admission_closed .* (?:stop|closed)=Some\(|stop: phase=controller_return .*outcome=Some\(Complete\)| t_us=\d+ \[dev-log\] devlog_end:'
        if ($starts.Count -gt 1 -or ($admitted -and $starts.Count -ne 1)) { $gaps.Add('start_clock') }
        $transport = ' capacity=[1-9]\d* initial=0 depth=(None|Some\(\d+\)) observed_peak=\d+ attempts=\d+ accepted=\d+ received=\d+ replaced=\d+ merged=0 full=\d+ closed=\d+ abandoned=\d+ received_max_us=(None|Some\(\d+\)) replaced_max_us=(None|Some\(\d+\))$'
        if ($records -cmatch 'stop: phase=controller_return .*outcome=Some\(Complete\) ') {
            foreach ($kind in 'ordinary','video_failure') {
                if (@($records -cmatch "fifo: channel=health operation=$kind snapshot=journal_exit$transport").Count -ne 1) { $gaps.Add("health/$kind") }
            }
        }
        foreach ($row in @($records -cmatch 'fifo: channel=')) {
            if ($row -cnotmatch $transport) { $gaps.Add('transport_fields') }
        }
        $summary = @($records -cmatch 'stop_summary: ')
        $stopPattern = 'stop_summary: fields=present rows=(?<rows>\d+) bytes=(?<bytes>\d+) outcome=(Some\((Complete|Cancelled|Incomplete)\)|None) requested=(true|false) timeout=(true|false) repair=(true|false|NA) second=(true|false|NA) authorization=(true|false|NA) replaced=(true|false|NA) media_started=(?<started>\d+) media_released=\k<started> start_available=(true|false) sent=(true|false) gaps=none$'
        if ($summary.Count -ne 1 -or $summary[0] -cnotmatch $stopPattern) { $gaps.Add('stop_summary') }
        else {
            $expectedCount = $Matches['rows']
            $expectedBytes = $Matches['bytes']
            $stopRows = @($records -cmatch '\] (?:(?:stop|manifest): phase=|approval_repair: action=(?:stage_video|stage_stills|closed_history|closed_png|overflow_compare|reuse_staged) )')
            $byteCount = 0L
            foreach ($row in $stopRows) {
                $byteCount += [Text.Encoding]::UTF8.GetByteCount(($row -creplace '^.*?\] ', ''))
                if ($row -cnotmatch '\] approval_repair: ' -and $row -cnotmatch ' qpc=(Some\(QpcTick\(-?\d+\)\)|QpcTick\(-?\d+\))( |$)') { $gaps.Add('stop/qpc') }
            }
            if ($expectedCount -ne [string]$stopRows.Count -or $expectedBytes -ne [string]$byteCount) { $gaps.Add('stop_rows') }
        }
        $priorImages = $null
        $firstImages = $null
        $passes = 0
        foreach ($pass in 'preliminary','second') {
            $begin = @($records -cmatch "stop: phase=$($pass)_begin ")
            $end = @($records -cmatch "stop: phase=$($pass)_end ")
            if (-not ($begin.Count + $end.Count)) { continue }
            if ($begin.Count -ne 1 -or $end.Count -ne 1) { $gaps.Add("stop/$pass/unfinished"); continue }
            $left = [array]::IndexOf($records, $begin[0])
            $right = [array]::IndexOf($records, $end[0])
            if ($left -ge $right -or $end[0] -cnotmatch ' revision=(\d+)(?: source_bytes=\d+)? prepare_us=\d+ stage_us=\d+ images_in=(\d+) images_out=(\d+)$') {
                $gaps.Add("stop/$pass/fields"); continue
            }
            $revision = $Matches[1]
            $imagesIn = [decimal]$Matches[2]
            $imagesOut = [decimal]$Matches[3]
            if ($imagesOut -gt $imagesIn -or ($null -ne $priorImages -and $priorImages -ne $imagesIn)) { $gaps.Add("stop/$pass/files") }
            if ($pass -eq 'preliminary') { $firstImages = $imagesIn }
            $priorImages = $imagesOut
            $passes++
            $within = @($records[$left..$right])
            if ($pass -eq 'preliminary' -and (@($within -cmatch "approval_repair: action=closed_history revision=$revision elapsed_us=\d+$").Count -ne 1 -or
                $end[0] -cnotmatch ' source_bytes=\d+ ')) { $gaps.Add('stop/history') }
            if (@($within -cmatch "approval_repair: action=closed_png revision=$revision provenance=").Count -ne 1) { $gaps.Add("stop/$pass/provenance") }
            $stills = @($within -cmatch 'approval_repair: action=stage_stills ')
            if ($stills.Count -ne 1 -or $stills[0] -cnotmatch 'elapsed_us=(\d+) temporary_files=[01] bytes=Some\(\d+\) links=LinkChanges \{ rows: (\d+), changed_rows: (\d+), file_removed: (\d+), seen_removed: (\d+), seen_materialized: (\d+) \} read_permission_us=(\d+) write_links_us=(\d+) input_bytes=Some\(\d+\)$') {
                $gaps.Add("stop/$pass/links")
            } else {
                $parts = [decimal]$Matches[7] + [decimal]$Matches[8]
                if ([decimal]$Matches[1] -lt $parts -or [decimal]$Matches[1] -gt ($parts + 1) -or
                    [decimal]$Matches[3] -gt [decimal]$Matches[2]) { $gaps.Add("stop/$pass/accounting") }
            }
        }
        foreach ($line in $records -cmatch 'approval_repair: action=closed_png ') {
            if ($line -cmatch ' revision=\d+ provenance=absent$') { continue }
            if ($line -cnotmatch ' revision=\d+ provenance=present rows=(\d+) bytes=(\d+) selected=(\d+) requests=(\d+) selection_us=\d+ permission_and_mark_us=\d+$' -or
                    [decimal]$Matches[4] -gt [decimal]$Matches[3] -or [decimal]$Matches[3] -gt [decimal]$Matches[1]) { $gaps.Add('stop/provenance_fields') }
        }
        if ($records -cmatch 'approval_repair: action=reuse_staged .* same_prefix=true$') {
            $reuse = @($records -cmatch 'approval_repair: action=reuse_staged ')
            if ($passes -ne 1 -or $reuse.Count -ne 1 -or $records -cmatch 'stop: phase=compare_begin ' -or
                $reuse[0] -cnotmatch ' revision=(\d+) same_prefix=true$' -or $Matches[1] -cne $revision -or
                @($records -cmatch "stop: phase=seal_end .* revision=$revision source_bytes=Some\(\d+\)$").Count -ne 1) {
                $gaps.Add('stop/unchanged_prefix')
            }
        }
        if ($records -cmatch 'stop: phase=compare_begin ') {
            $decisions = @($records -cmatch 'stop: phase=compare_end ')
            if ($decisions.Count -ne 1 -or $decisions[0] -cnotmatch ' provisional=(\d+) sealed=(\d+) second_pass=(true|false) compare_us=\d+$') {
                $gaps.Add('stop/decision')
            } else {
                $changed = $Matches[3] -ceq 'true'
                $sealed = $Matches[2]
                if ([decimal]$sealed -lt [decimal]$Matches[1] -or ($changed -and $sealed -ceq $Matches[1]) -or
                    $passes -ne (1 + [int]$changed) -or @($records -cmatch "approval_repair: action=reuse_staged revision=$sealed$").Count -ne [int](-not $changed) -or
                    @($records -cmatch "stop: phase=seal_end .* revision=$sealed source_bytes=Some\(\d+\)$").Count -ne 1) { $gaps.Add('stop/second_pass') }
            }
        }
        foreach ($line in $records -cmatch 'approval_repair: action=overflow_compare ') {
            if ($line -cnotmatch ' targets=[1-9]\d* rows=\d+ journal_bytes=\d+ more=(true|false) elapsed_us=\d+$') { $gaps.Add('stop/overflow') }
        }
        if ($records -cmatch 'stop: phase=png_cleanup_begin ') {
            $cleanup = @($records -cmatch 'stop: phase=png_cleanup_end ')
            if ($cleanup.Count -ne 1 -or $cleanup[0] -cnotmatch ' inventory=(\d+) kept=(\d+) removed=(\d+) resident=\d+ elapsed_us=\d+$' -or
                [decimal]$Matches[1] -ne $firstImages -or [decimal]$Matches[2] -ne $priorImages -or
                [decimal]$Matches[1] -ne ([decimal]$Matches[2] + [decimal]$Matches[3])) { $gaps.Add('stop/png_inventory') }
        }
        $stopEnd = @($records -cmatch 'devlog_end:')
        $id = [regex]::Escape($ExpectedRun)
        if ($stopEnd.Count -ne 1 -or $stopEnd[0] -cnotmatch "devlog_end: run_id=$id lost_lines=0 failed_lines=0 submitted=(\d+) received=\1 remaining=0$" -or
                $summary.Count -ne 1 -or [array]::IndexOf($records, $summary[0]) -ge [array]::IndexOf($records, $stopEnd[0])) {
            $gaps.Add('stop_devlog_end')
        }
        foreach ($phase in 'wait_metadata','metadata_released','controller_return','result_sent') {
            if (@($records -cmatch "stop: phase=$phase .*qpc=Some\(QpcTick\(-?\d+\)\)").Count -ne 1) { $gaps.Add("stop/$phase") }
        }
    }
    $expectedRows = New-Object 'System.Collections.Generic.List[string]'
    $corrections = @{}
    if ($ExactTest -and $testName.EndsWith('::fifo_transport_matrix')) {
        $dev = if ($Name.EndsWith(' without dev-log')) { 'false' } else { 'true' }
        $series = @($records -cmatch '^PERF_FIFO transport ')
        if ($series.Count -ne 30 -or @($records -cmatch '^PERF_LAST phase=fifo_begin ').Count -ne 36 -or
            @($records -cmatch '^PERF_LAST phase=fifo_verify ').Count -ne 36) { $gaps.Add('transport_rows') }
        foreach ($writers in 1,4) {
            foreach ($kind in 'empty','working','overflow') {
                foreach ($iteration in 0..5) {
                    $key = "dev=$dev case=$kind producers=$writers repeat=$iteration"
                    if (@($records -ceq "PERF_LAST phase=fifo_begin $key").Count -ne 1) { $gaps.Add("$key/start") }
                    $checks = @($records -cmatch "^PERF_LAST phase=fifo_verify $key ")
                    $check = "^PERF_LAST phase=fifo_verify $key expected_received=(\d+) actual_received=(\d+) sent=(\d+) evicted=(\d+) expected_closed=0 closed=0 drained=true wall_ns=([1-9]\d*)$"
                    if ($checks.Count -ne 1 -or $checks[0] -cnotmatch $check) { $gaps.Add("$key/verify"); continue }
                    $expected = [int]$Matches[1]
                    $received = [int]$Matches[2]
                    $sent = [int]$Matches[3]
                    $evicted = [int]$Matches[4]
                    $wall = [long]$Matches[5]
                    $attempts = if ($kind -eq 'empty') { 0 } else { 200000 }
                    if ($expected -ne $received -or $sent -ne $attempts -or $received + $evicted -ne $sent -or
                        ($kind -eq 'overflow' -and $received -ne 10) -or ($kind -eq 'working' -and $received -lt 1)) { $gaps.Add("$key/balance") }
                    if ($iteration -eq 0) { continue }
                    $n = if ($kind -eq 'empty') { 200000 } else { $received }
                    $pattern = "^PERF_FIFO transport $key capacity=10 ops=200000 sent=$sent received=$received evicted=$evicted closed=0 wall_ns=$wall cpu_100ns=(\d+) ops_s=(\d+) distribution_ns=$n,(\d+),(\d+),(\d+),(\d+)$"
                    $rows = @($series -cmatch "^PERF_FIFO transport $key ")
                    if ($rows.Count -ne 1 -or $rows[0] -cnotmatch $pattern) { $gaps.Add("$key/metrics"); continue }
                    $ticks = [long]$Matches[1]
                    $throughput = [long]$Matches[2]
                    $sum = [long]$Matches[3]
                    $median = [long]$Matches[4]
                    $tail = [long]$Matches[5]
                    $max = [long]$Matches[6]
                    if ($throughput -ne [Math]::Floor(200000000000000.0 / $wall) -or
                        $median -gt $tail -or $tail -gt $max -or $max -gt $sum) { $gaps.Add("$key/distribution") }
                }
            }
        }
    }
    if ($ExactTest -and $Name -match '::history_performance_stress_matrix( without dev-log)?$') {
        $layout = @($records -cmatch '^PERF_EVIDENCE_LAYOUT ')
        if ($layout.Count -ne 1 -or $layout[0] -cnotmatch '^PERF_EVIDENCE_LAYOUT raw=[1-9]\d* command=([1-9]\d*) queued=([1-9]\d*) timing_extra=(\d+) capacity=10000 batch=256 queue_payload=([1-9]\d*) batch_payload=0 sender_handle=[1-9]\d* receiver_handle=[1-9]\d* shared=[1-9]\d* senders=[1-9]\d* allocator_overhead=NA_not_exposed$') {
            $gaps.Add('evidence_layout')
        } elseif (([long]$Matches[1] + [long]$Matches[3]) -ne [long]$Matches[2] -or
                  ([long]$Matches[2] * 10000) -ne [long]$Matches[4]) {
            $gaps.Add('evidence_layout/bytes')
        }
        # Only the history fixture routes the actual sink to standard output.
        # The workspace overflow self-test inspects its own private file.
        if ($Name.EndsWith(' without dev-log')) {
            if (-not ($records -match '^PERF history_diagnostics dev_log=false sink=disabled counters=NA$')) { $gaps.Add('logger_mode') }
            if ($records -match 'devlog_end:') { $gaps.Add('unexpected_logger') }
        } else {
            if (-not ($records -match '^PERF history_diagnostics dev_log=true sink=fixture_file counters=owner_timing$')) { $gaps.Add('logger_mode') }
            foreach ($metric in 'order_sort','order_resolve') {
                if (-not ($records -cmatch "owner_timing: .* $metric=[1-9]\d*/\d+/\d+@")) { $gaps.Add("history/owner/$metric") }
            }
            foreach ($size in 10,100,1000,5000) { $expectedRows.Add("history,$size,0") }
            $id = [regex]::Escape($ExpectedRun)
            $end = @($records -match 'devlog_end:')
            if ($end.Count -ne 1 -or $end[0] -cnotmatch "devlog_end: run_id=$id lost_lines=(\d+) failed_lines=(\d+) submitted=(\d+) received=(\d+) remaining=0$") {
                $gaps.Add('devlog_end')
            } elseif ($Matches[1] -eq '0' -and $Matches[3] -ne $Matches[4]) {
                $gaps.Add('devlog_accounting')
            }
            if (-not ($records -match 'log_io: calls=[1-9]\d* .*failed_lines=\d+$')) { $gaps.Add('log_io') }
            $finalBatches = @($records -match 'evidence_io: final=true ')
            if ($finalBatches.Count -ne 4) { $gaps.Add('evidence_batches') }
            foreach ($batch in $finalBatches) {
                foreach ($field in 'capacity','initial_depth','depth','peak','merged','append_received','append_age_max_us','prefix_received','prefix_age_max_us','written_revision','bytes','batches','max_batch','append_us','prefix_us','buffered_requests','disk_requests','reused','unread_replies') {
                    if ($batch -notmatch " $field=\d+( |$)") { $gaps.Add("evidence_io/$field") }
                }
                if ($batch -notmatch ' capacity=10000 initial_depth=0 depth=0 ' -or
                    $batch -notmatch ' max_batch=([1-9]\d*) ' -or [long]$Matches[1] -gt 256) { $gaps.Add('evidence_io/limits') }
                if ($batch -notmatch ' synced_revision=(None|Some\(\d+\)) ') { $gaps.Add('evidence_io/synced_revision') }
            }
            if (@($records -match 'evidence_seal: result=ok revision=\d+ buffered_flushes=\d+ disk_syncs=[1-9]\d* disk_max_us=\d+$').Count -ne 4) { $gaps.Add('evidence_sync') }
            if ($records -match 'devlog: evicted_lines=[1-9]') { $gaps.Add('devlog_evicted') }
            if (-not ($records -match 'devlog: evicted_lines=\d+ transport=')) { $gaps.Add('devlog_transport') }
        }
        foreach ($size in 10,100,1000,5000) {
            if (@($records -match "^PERF history=$size burst=$size intermediate_prefixes=0 prefix_wait_us=NA$").Count -ne 1) { $gaps.Add("history/$size/prefix_wait") }
            if (@($records -match "^PERF history=$size before_seal_report_us=\d+$").Count -ne 1) { $gaps.Add("history/$size/report") }
            if (@($records -match "^PERF_LAST phase=before_evidence_seal history=$size$").Count -ne 1) { $gaps.Add("history/$size/pre_seal") }
            if (@($records -match "^PERF_HISTORY_SEAL history=$size revision=\d+ bytes=\d+ prefix_rows=\d+ prefix_bytes=\d+$").Count -ne 1) { $gaps.Add("history/$size/seal") }
            foreach ($phase in 'feed','cold_adoption','warm_video_permission','warm_adoption','append_one_and_adopt','late_invalidation','full_reference_check') {
                if (@($records -match "^PERF phase=$phase history=$size n=[1-9]\d* total_us=\d+ p50_us=\d+ p95_us=\d+ max_us=\d+$").Count -ne 1) {
                    $gaps.Add("history/$size/$phase")
                }
            }
        }
    }
    foreach ($row in $records -cmatch '^PERF_(?:ENV|JOINT(?:_RESULT|_FEED|_PNG_EXIT)?|EVIDENCE|PNG|REFERENCES|CORRECTION) ') {
        $tag, $json = $row -split ' ',2
        if ($json -cnotmatch '^\{.*\}$') { $gaps.Add("$tag/invalid_json"); continue }
        try { $item = ConvertFrom-Json -InputObject $json -ErrorAction Stop }
        catch { $gaps.Add("$tag/invalid_json"); continue }
        if ($tag -cin @('PERF_ENV','PERF_JOINT','PERF_JOINT_RESULT','PERF_EVIDENCE','PERF_PNG','PERF_CORRECTION')) {
            if ($item.case -isnot [string] -or $item.case -cnotmatch '^(joint|joint_png|png_(?:stable|late|idle|append|withdraw|epoch|history|1080|2160)|register_distinct|register_repeated)$') {
                $gaps.Add("$tag/invalid_case")
            }
            Test-MetricFields $item @('repeat') $tag $gaps
            if ($item.case -cne 'joint') { Test-MetricFields $item @('size') $tag $gaps }
        }
        if ($tag -eq 'PERF_ENV' -and $item.fixture_root -cne 'redacted') { $gaps.Add('env/privacy_marker') }
    }
    $jointSlots = if ($Name.EndsWith('::joint_capture_registration_4k_stress')) { 150 } else { 600 }
    $pngFields = 'jobs_offered','jobs_accepted','jobs_evicted','jobs_rejected','new_images','deduplicated_jobs','pending_at_exit','dropped_at_processing','failed_jobs','queue_peak','queue_wait_max_us','processing_max_us'
    if ($ExactTest -and $Name -match '::(png_live_correction_stress_matrix|joint_capture_registration(?:_4k)?_stress)$') {
        # The existing fixtures close their journal before the next PERF_ENV.
        # Attribution therefore uses that boundary even for asynchronous writes.
        $corrections = @{}
        $references = @{}
        $current = $null
        foreach ($row in $records -match '^PERF_(ENV|CORRECTION|REFERENCES) ') {
            $tag, $json = $row -split ' ',2
            try { $item = ConvertFrom-Json -InputObject $json -ErrorAction Stop }
            catch { $gaps.Add("$tag/invalid_json"); continue }
            if ($tag -eq 'PERF_ENV') {
                $current = if ($item.case -eq 'joint') { "joint_png,$jointSlots,0" } else { "$($item.case),$($item.size),$($item.repeat)" }
                $references[$current] = 0
            } elseif ($null -eq $current) { $gaps.Add("$tag/no_env") }
            elseif ($tag -eq 'PERF_REFERENCES') {
                $references[$current]++
                Test-MetricFields $item @('targets','scan_rows','scan_us','input_rows','input_bytes','temporary_files') "$current/references" $gaps
                Test-MetricFields $item.links @('rows','changed_rows','file_removed','seen_removed','seen_materialized') "$current/links" $gaps
                if ($current -cmatch '^png_withdraw,(\d+),' -and ($item.input_rows -ne [int]$Matches[1] -or
                    $item.temporary_files -ne 1 -or $item.links.changed_rows -ne 1 -or $item.links.file_removed -ne 1)) {
                    $gaps.Add("$current/reference_change")
                }
                if ($item.temporary_files -gt 0) { Test-MetricFields $item @('temporary_bytes','rewrite_us') "$current/rewrite" $gaps }
            } else {
                $key = "$($item.case),$($item.size),$($item.repeat)"
                if ($current -cne $key -or $corrections.ContainsKey($key)) { $gaps.Add("$key/correction_identity") }
                $corrections[$key] = $item.metrics
                $m = $item.metrics
                Test-MetricFields $m @('passes','full','suffix','retry','withdrawal','epoch_change','empty_prefix','no_unread_rows','no_candidates','start_offset','selection_us','read_rows','read_bytes','selected','checked','rejected','source_orders','resolved_orders','source_rows','rewrite_requests') "$key/correction" $gaps
                Test-PngPrefixMetrics $m "$key/correction" $gaps
                if ($item.full_passes -isnot [array] -or $item.full_passes.Count -ne $m.full) { $gaps.Add("$key/full_count") }
                $lastPass = 0
                foreach ($pass in $item.full_passes) {
                    Test-MetricFields $pass @('pass','revision','rows','bytes','history_rows','history_bytes','new_rows','selected','checked','rejected','selection_us','rewrites') "$key/full" $gaps
                    Test-PngPrefixMetrics $pass "$key/full" $gaps
                    if ($pass.pass -le $lastPass -or $pass.pass -gt $m.passes -or $pass.rows -eq 0 -or $pass.bytes -eq 0 -or
                        $pass.history_rows -ne $pass.revision -or $pass.selected -gt $pass.rows -or $pass.new_rows -gt $pass.rows -or
                        $pass.retry -isnot [bool] -or $pass.withdrawal -isnot [bool] -or $pass.changes -isnot [bool] -or
                        -not ($pass.retry -or $pass.withdrawal -or $pass.changes -or $pass.new_rows)) { $gaps.Add("$key/full_trigger") }
                    $lastPass = $pass.pass
                }
                if ($m.passes -gt $m.empty_prefix) { Test-MetricFields $m @('revision') $key $gaps }
                if ($m.passes -gt ($m.empty_prefix + 1)) { Test-MetricFields $m @('previous_revision') $key $gaps }
                $timings = @{ correction_source=$m.source_orders; correction_resolve=$m.resolved_orders; correction_permission=$m.checked; correction_rewrite=$m.rewrite_requests }
                foreach ($phase in $timings.Keys) {
                    if ($timings[$phase] -gt 0 -and @($records -match "^PERF_CSV,$key,$phase,[1-9]\d*(,\d+){4}$").Count -ne 1) { $gaps.Add("$key/$phase") }
                }
            }
        }
        foreach ($key in $references.Keys) {
            if (-not $corrections.ContainsKey($key)) { $gaps.Add("$key/correction") }
            elseif ($references[$key] -ne $corrections[$key].rewrite_requests) { $gaps.Add("$key/reference_count") }
        }
    }
    if ($ExactTest -and $Name -match '::(png_live_correction|registration_dependency)_stress_matrix$') {
        $png = $Name.EndsWith('::png_live_correction_stress_matrix')
        $sizes = if ($png) { 1,20,80 } else { 1,128,589,1000 }
        $cases = if ($png) { 'png_stable','png_late','png_idle','png_append','png_withdraw','png_epoch','png_history','png_1080','png_2160' } else { 'register_distinct','register_repeated' }
        $expectedCount = $sizes.Count * $cases.Count * 3
        if (@($records -cmatch '^PERF_ENV ').Count -ne $expectedCount) { $gaps.Add('env/count') }
        if ($png) {
            foreach ($tag in 'PERF_PNG ','PERF_CORRECTION ','PERF_LOOP,','PERF_NA,') {
                if (@($records -cmatch "^$tag").Count -ne $expectedCount) { $gaps.Add("$tag/count") }
            }
        } elseif (@($records -cmatch '^PERF_COUNTS,').Count -ne $expectedCount) { $gaps.Add('counts/count') }
        $pixels = if ($png) { 'per_env' } else { '8x6' }
        if (@($records -ceq "PERF_WORKLOAD,version=2,seed=0,repeat=3,queue=20,pixels=$pixels,video_codec=excluded,png_codec=native,gate=reported_separately").Count -ne 1) { $gaps.Add('workload_schema') }
        if (@($records -match '^PERF_CSV_HEADER,case,size,repeat,phase,n,total_us,p50_us,p95_us,max_us$').Count -ne 1) { $gaps.Add('total_schema') }
        if ($png -and @($records -match '^PERF_PHASE_CSV_HEADER,case,size,repeat,work_phase,stage,n,total_us,p50_us,p95_us,max_us$').Count -ne 1) { $gaps.Add('phase_schema') }
        $outputs = @{}
        foreach ($row in $records -match '^PERF_(PNG|ENV) ') {
            $tag, $json = $row -split ' ',2
            try { $item = ConvertFrom-Json -InputObject $json -ErrorAction Stop }
            catch { $gaps.Add("$tag/invalid_json"); continue }
            $key = "$($item.case),$($item.size),$($item.repeat)"
            if ($outputs.ContainsKey("$tag/$key")) { $gaps.Add("$tag/$key/duplicate") }
            $outputs["$tag/$key"] = $item
        }
        foreach ($case in $cases) {
            foreach ($size in $sizes) {
                foreach ($repeat in 0..2) {
                    $key = "$case,$size,$repeat"
                    $expectedRows.Add($key)
                    if (-not $outputs.ContainsKey("PERF_ENV/$key")) { $gaps.Add("$key/env") }
                    if ($png) {
                        if (@($records -ceq "PERF_NA,$key,png_source_age,synthetic_evidence_clock_not_live_qpc").Count -ne 1) { $gaps.Add("$key/source_age") }
                        $environment = $outputs["PERF_ENV/$key"]
                        Test-MetricFields $environment @('width','height','queued','initial_history_rows','initial_history_bytes','initial_history_us') "$key/env" $gaps
                        $extent = switch ($case) { 'png_1080' { '1920x1080' } 'png_2160' { '3840x2160' } default { '8x6' } }
                        $historyRows = if ($case -eq 'png_history') { 101 } else { 2 }
                        if ("$($environment.width)x$($environment.height)" -cne $extent -or $environment.queued -ne 20 -or
                            $environment.initial_history_rows -ne $historyRows -or $environment.initial_history_bytes -le 0) { $gaps.Add("$key/workload") }
                        $item = $outputs["PERF_PNG/$key"]
                        if ($null -eq $item) { $gaps.Add("$key/png") }
                        else {
                            Test-MetricFields $item @('scheduled','generated','missed_source_slots','observer_gate_us') $key $gaps
                            Test-MetricFields $item.png $pngFields "$key/png" $gaps
                            if ($item.worker_ok -isnot [bool]) { $gaps.Add("$key/worker_ok") }
                            if ($item.scheduled -ne 20 -or $item.generated + $item.missed_source_slots -ne 20 -or
                                $item.png.jobs_offered -ne $item.generated) { $gaps.Add("$key/jobs") }
                            if ($case -cin 'png_stable','png_late') {
                                Test-MetricFields $item.history_update @('rows','bytes','us') "$key/history_update" $gaps
                                if ($item.history_update.rows -le $historyRows -or $item.history_update.bytes -le $environment.initial_history_bytes) {
                                    $gaps.Add("$key/history_prefix")
                                }
                            } elseif ($null -ne $item.history_update -or 'history_update' -cnotin $item.PSObject.Properties.Name) {
                                $gaps.Add("$key/unexpected_history_update")
                            }
                            if ($corrections[$key].prefix_captures -lt $size) { $gaps.Add("$key/prefix_initial") }
                            if ($case -eq 'png_late' -and $corrections[$key].prefix_fallbacks -lt 1) { $gaps.Add("$key/prefix_late") }
                            if ($case -eq 'png_withdraw' -and ($corrections[$key].withdrawal -lt 1 -or $references[$key] -lt 1)) {
                                $gaps.Add("$key/withdrawal")
                            }
                            if ($case -eq 'png_idle' -and @($records -cmatch "^PERF_PHASE_CSV,$key,update,png_correction_active,").Count) {
                                $gaps.Add("$key/idle")
                            }
                        }
                        foreach ($phase in 'initial','update') {
                            if (@($records -match "^PERF_PHASE_CSV,$key,$phase,png_correction,1(,\d+){4}$").Count -ne 1) { $gaps.Add("$key/$phase") }
                        }
                        foreach ($metric in 'png_correction','png_attempt','png_queue_age','png_hash','png_encode','png_file_io','png_write','png_sync','png_publish','png_provenance') {
                            $totals = @($records -match "^PERF_CSV,$key,$metric,[1-9]\d*(,\d+){4}$")
                            if ($totals.Count -ne 1) { $gaps.Add("$key/$metric"); continue }
                            $parts = @($records -match "^PERF_PHASE_CSV,$key,(initial|update|steady),$metric,[1-9]\d*(,\d+){4}$")
                            $n = 0L
                            $us = 0L
                            $seen = @{}
                            foreach ($part in $parts) {
                                $cells = $part.Split(',')
                                if ($seen.ContainsKey($cells[4])) { $gaps.Add("$key/$metric/duplicate_phase") }
                                $seen[$cells[4]] = $true
                                $n += [decimal]$cells[6]
                                $us += [decimal]$cells[7]
                            }
                            $total = $totals[0].Split(',')
                            if ($n -ne [decimal]$total[5] -or $us -ne [decimal]$total[6]) { $gaps.Add("$key/$metric/partition") }
                        }
                        if (@($records -match "^PERF_LOOP,$key,wall_including_gate_us=\d+,observer_gate_us=\d+,queue_wait_including_gate_max_us=\d+,queue_peak=\d+,new_images=\d+$").Count -ne 1) { $gaps.Add("$key/loop") }
                    } else {
                        $uniqueSources = if ($case -eq 'register_repeated') { 1 } else { $size }
                        if (@($records -ceq "PERF_COUNTS,$key,unique_sources=$uniqueSources,confirmed_rows=$size").Count -ne 1) { $gaps.Add("$key/counts") }
                        if (@($records -match "^PERF_CSV,$key,video_register,1(,\d+){4}$").Count -ne 1) { $gaps.Add("$key/video_register") }
                    }
                }
            }
        }
    }
    if ($ExactTest -and $Name -cmatch '::joint_capture_registration(?:_4k)?_stress$') {
        $expectedRows.Add("joint_register,$jointSlots,0")
        $expectedRows.Add("joint_png,$jointSlots,0")
        foreach ($tag in 'PERF_JOINT_FEED','PERF_JOINT_PNG_EXIT') {
            $data = @($records -cmatch "^$tag ")
            if ($data.Count -ne 1) { $gaps.Add($tag); continue }
            try { $item = ConvertFrom-Json -InputObject ($data[0].Substring($tag.Length + 1)) -ErrorAction Stop }
            catch { $gaps.Add("$tag/invalid_json"); continue }
            if ($tag -eq 'PERF_JOINT_PNG_EXIT') {
                Test-MetricFields $item.png $pngFields "$tag/png" $gaps
                if ('error' -notin $item.PSObject.Properties.Name) { $gaps.Add("$tag/error") }
            } else {
                Test-MetricFields $item @('generated','missed_source_slots','native_missed','prepare_blocked','observed_read_attempts','png_planned_windows','png_unoffered_windows') $tag $gaps
                if ($item.phase -cne 'closed' -or $item.panicking -isnot [bool]) { $gaps.Add("$tag/final") }
                foreach ($field in 'service','feed_policy_refresh','image','publication','drain_policy_refresh') {
                    if ($item.$field.Count -ne 3) { $gaps.Add("$tag/$field") }
                    foreach ($number in $item.$field) {
                        if (($number -isnot [int] -and $number -isnot [long]) -or $number -lt 0) { $gaps.Add("$tag/$field/value") }
                    }
                }
            }
        }
        $fields = @{
            PERF_ENV = 'fps','scheduled','registration_batch','queue_capacity','png_offer_window_slots','png_planned_windows'
            PERF_EVIDENCE = 'accepted_snapshot_rows','setup_read_attempts'
            PERF_JOINT = 'scheduled','generated','observed_read_attempts','missed_source_slots','native_missed','prepare_blocked','consumed','send_ok','send_evicted_oldest','send_disconnected','png_selection_offered','png_selection_rejected','feed_us'
            PERF_JOINT_RESULT = 'register_calls','correction_calls','observed_overlap_us','png_selected'
        }
        foreach ($phase in $fields.Keys) {
            $data = @($records -match "^$phase ")
            if ($data.Count -ne 1) { $gaps.Add($phase); continue }
            try { $item = ConvertFrom-Json -InputObject ($data[0].Substring($phase.Length + 1)) -ErrorAction Stop }
            catch { $gaps.Add("$phase/invalid_json"); continue }
            if ($item.case -cne 'joint' -or $null -eq $item.repeat -or $item.repeat -ne 0) { $gaps.Add("$phase/identity") }
            Test-MetricFields $item $fields[$phase] $phase $gaps
            if ($phase -eq 'PERF_JOINT_RESULT') {
                Test-MetricFields $item.png $pngFields "$phase/png" $gaps
                Test-MetricFields $item.capture @('video_pressure','video_discarded','rejected_approval','still_readbacks_completed','still_map_copy_max_us') "$phase/capture" $gaps
                if ($item.register_calls -gt 0 -and @($records -match "^PERF_CSV,joint_register,$jointSlots,0,video_register,$($item.register_calls)(,\d+){4}$").Count -ne 1) { $gaps.Add('joint_register/video_register') }
                if ($item.png.new_images -gt 0) {
                    foreach ($metric in 'png_encode','png_file_io','png_sync','png_publish') {
                        if (@($records -match "^PERF_CSV,joint_png,$jointSlots,0,$metric,[1-9]\d*(,\d+){4}$").Count -ne 1) { $gaps.Add("joint_png/$metric") }
                    }
                }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::joint_capture_registration_4k_stress')) {
        $jointRows = @{}
        foreach ($tag in 'PERF_JOINT_CODEC','PERF_JOINT_INPUT','PERF_JOINT','PERF_JOINT_RESULT','PERF_ENV') {
            $data = @($records -cmatch "^$tag ")
            if ($data.Count -ne 1) { $gaps.Add("$tag/count"); continue }
            try { $jointRows[$tag] = ConvertFrom-Json -InputObject ($data[0].Substring($tag.Length + 1)) -ErrorAction Stop }
            catch { $gaps.Add("$tag/invalid_json") }
        }
        if ($jointRows.Count -eq 5) {
            $codecRow = $jointRows.PERF_JOINT_CODEC
            $inputRow = $jointRows.PERF_JOINT_INPUT
            $feedRow = $jointRows.PERF_JOINT
            $endRow = $jointRows.PERF_JOINT_RESULT
            Test-MetricFields $codecRow @('width','height','fps','submitted','output','registered','native','bytes') 'joint4k' $gaps
            Test-MetricFields $inputRow @('events','dropped') 'joint4k/input' $gaps
            if ($codecRow.width -ne 3840 -or $codecRow.height -ne 2160 -or $codecRow.fps -ne 15 -or
                $jointRows.PERF_ENV.codec -cne 'software_h264' -or $feedRow.scheduled -ne 150) { $gaps.Add('joint4k/format') }
            Test-MetricFields $endRow @('png_during_feed') 'joint4k/png' $gaps
            if ($endRow.png_during_feed -lt 1 -or $inputRow.events -ne $feedRow.png_selection_offered -or $inputRow.dropped -ne 0 -or
                $endRow.png.new_images -lt 1) { $gaps.Add('joint4k/events') }
            $pictures = 0L
            $parts = @($codecRow.segments)
            for ($i = 0; $i -lt $parts.Count; $i++) {
                $part = $parts[$i]
                if (($part -isnot [int] -and $part -isnot [long]) -or $part -lt 1 -or $part -gt 30 -or
                    ($i -lt ($parts.Count - 1) -and $part -ne 30)) { $gaps.Add('joint4k/segment'); continue }
                $pictures += $part
            }
            if ($parts.Count -lt 2 -or $parts.Count -ne $endRow.register_calls -or $codecRow.bytes -lt 1 -or
                $pictures -ne $feedRow.consumed -or $pictures -ne $codecRow.submitted -or $pictures -ne $codecRow.output -or
                $pictures -ne $codecRow.registered -or $pictures -ne $codecRow.native) { $gaps.Add('joint4k/accounting') }
            foreach ($metric in 'mp4_finalize','mp4_release','mp4_sync') {
                if (@($records -cmatch "^PERF_CSV,joint_png,150,0,$metric,$($parts.Count)(,\d+){4}$").Count -ne 1) { $gaps.Add("joint4k/$metric") }
            }
            foreach ($metric in 'ready_to_process_input','mft_input') {
                if (@($records -cmatch "^PERF_CSV,joint_register,150,0,$metric,$pictures(,\d+){4}$").Count -ne 1) { $gaps.Add("joint4k/$metric") }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::mf_nv12_recording_comparison')) {
        $runs = @($records -cmatch '^PERF_MF_M7 ' | ForEach-Object { ($_ -creplace '^PERF_MF_M7 ', '') | ConvertFrom-Json })
        $times = @($records -cmatch '^PERF_MF_M7_TIME ' | ForEach-Object { ($_ -creplace '^PERF_MF_M7_TIME ', '') | ConvertFrom-Json })
        if ($runs.Count -ne 6 -or $times.Count -ne 6) { $gaps.Add('mf_recording/count') }
        foreach ($width in @(1920,3840)) {
            foreach ($case in @('C4','direct','M7')) {
                $m = @($runs | Where-Object { $_.width -eq $width -and $_.case -eq $case })
                $t = @($times | Where-Object { $_.width -eq $width -and $_.case -eq $case })
                $mixed = $case -eq 'M7'
                $total = if ($mixed) { 20 } else { 30 }
                $fresh = if ($mixed) { 11 } else { 30 }
                $native = if ($case -eq 'C4') { 0 } else { $fresh }
                if ($m.Count -ne 1 -or $t.Count -ne 1 -or $m[0].submitted -ne $total -or $m[0].output -ne $total -or
                    $m[0].fresh -ne $fresh -or $m[0].released_native -ne $native -or $m[0].repeated -ne ($total - $fresh) -or
                    $m[0].native_fresh -ne $native -or $m[0].native_repeats -ne ($total - $fresh) -or
                    $m[0].withdrawn -ne $mixed -or $m[0].stop -ne $mixed -or $t[0].ready_to_process_input_us.n -ne $fresh -or
                    ($mixed -and ($m[0].pending -lt 3 -or $m[0].pending_us_max -le 0 -or ($m[0].segments -join ',') -ne '15,5'))) {
                    $gaps.Add("mf_recording/$width/$case")
                }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::mf_nv12_pending_comparison')) {
        $configs = @($records -cmatch '^PERF_MF_M6_CONFIG ' | ForEach-Object { ($_ -creplace '^PERF_MF_M6_CONFIG ', '') | ConvertFrom-Json })
        $runs = @($records -cmatch '^PERF_MF_M6 ' | ForEach-Object { ($_ -creplace '^PERF_MF_M6 ', '') | ConvertFrom-Json })
        if ($configs.Count -ne 10 -or $runs.Count -ne 10 -or @($records -cmatch '^PERF_MF_M6_ERROR ').Count) { $gaps.Add('mf_pending/count') }
        foreach ($width in @(1920,3840)) {
            foreach ($case in @('M6.2','M6.3','M6.4','M6.5','M6.6')) {
                $c = @($configs | Where-Object { $_.width -eq $width -and $_.run -eq $case -and $_.case -eq 'M6.1' })
                $m = @($runs | Where-Object { $_.width -eq $width -and $_.case -eq $case })
                $n = if ($case -eq 'M6.6') { 20 } elseif ($case -eq 'M6.5') { 29 } else { 30 }
                $withdrawn = [int]($case -eq 'M6.5')
                if ($c.Count -ne 1 -or $m.Count -ne 1 -or $m[0].submitted -ne $n -or $m[0].output -ne $n -or
                    $m[0].released -ne ($n + $withdrawn) -or $m[0].withdrawn -ne $withdrawn -or
                    $m[0].fallback -ne 0 -or $m[0].peak_leases -ne 1 -or $m[0].reuse_after_release -ne ($n - 1) -or
                    $m[0].stop -ne ($case -eq 'M6.6') -or $m[0].prepare_ns.n -ne $n -or
                    ($case -in @('M6.4','M6.5') -and $m[0].pending -lt 1) -or
                    ($case -eq 'M6.6' -and ($m[0].pending -lt 2 -or ($m[0].segments -join ',') -ne '15,5'))) {
                    $gaps.Add("mf_pending/$width/$case")
                }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::mf_nv12_handoff_and_reuse')) {
        $handoffs = @($records -cmatch '^PERF_MF_HANDOFF ' | ForEach-Object { ($_ -creplace '^PERF_MF_HANDOFF ', '') | ConvertFrom-Json })
        $reuse = @($records -cmatch '^PERF_MF_REUSE ' | ForEach-Object { ($_ -creplace '^PERF_MF_REUSE ', '') | ConvertFrom-Json })
        if ($handoffs.Count -ne 8 -or $reuse.Count -ne 8) { $gaps.Add('mf_handoff/count') }
        foreach ($width in @(1920,3840)) {
            $height = if ($width -eq 1920) { 1080 } else { 2160 }
            foreach ($wrapped in @($false,$true)) {
                foreach ($forced in @($true,$false)) {
                    $h = @($handoffs | Where-Object { $_.width -eq $width -and $_.wrapped -eq $wrapped -and $_.forced -eq $forced })
                    if ($h.Count -ne 1 -or $h[0].verified -ne ($width * $height * 3 / 2) -or
                        $h[0].cancelled -ne 1 -or $h[0].evicted -ne 1 -or $h[0].closed -ne 1 -or
                        $h[0].drained -ne 1) { $gaps.Add("mf_handoff/$width/$wrapped/$forced") }
                    $m = @($reuse | Where-Object { $_.width -eq $width -and $_.wrapped -eq $wrapped -and $_.forced -eq $forced })
                    if ($m.Count -ne 1 -or $m[0].paced -eq $forced -or $m[0].submitted -ne 30 -or
                        $m[0].output -ne 30 -or $m[0].withdrawn -ne [int]$forced -or
                        $m[0].released -ne (30 + [int]$forced) -or
                        ($m[0].direct + $m[0].fallback) -ne 30 -or $m[0].direct -lt 1 -or
                        $m[0].reuse_after_release -ne ($m[0].direct - 1) -or
                        ($forced -and $m[0].fallback -lt 1)) { $gaps.Add("mf_reuse/$width/$wrapped/$forced") }
                }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::mf_nv12_input_comparison')) {
        $contracts = @($records -cmatch '^PERF_MF_CONTRACT ' | ForEach-Object { ($_ -creplace '^PERF_MF_CONTRACT ', '') | ConvertFrom-Json })
        $cases = @($records -cmatch '^PERF_MF_INPUT ' | ForEach-Object { ($_ -creplace '^PERF_MF_INPUT ', '') | ConvertFrom-Json })
        $leases = @($records -cmatch '^PERF_MF_OWNERSHIP ' | ForEach-Object { ($_ -creplace '^PERF_MF_OWNERSHIP ', '') | ConvertFrom-Json })
        if ($contracts.Count -ne 2 -or $cases.Count -ne 6 -or $leases.Count -ne 2) { $gaps.Add('mf_input/count') }
        foreach ($width in @(1920,3840)) {
            if (@($contracts | Where-Object { $_.width -eq $width }).Count -ne 1) { $gaps.Add("mf_contract/$width") }
            $lease = @($leases | Where-Object { $_.width -eq $width })
            if ($lease.Count -ne 1 -or $lease[0].submitted -ne 30 -or $lease[0].output -ne 30 -or
                $lease[0].withdrawn -ne 1 -or $lease[0].released -ne 31 -or
                -not $lease[0].overlap -or -not $lease[0].held_through_finish) { $gaps.Add("mf_lease/$width") }
            foreach ($variant in 'M2.1','M2.2','M2.3') {
                $m = @($cases | Where-Object { $_.width -eq $width -and $_.case -ceq $variant })
                if ($m.Count -ne 1 -or $m[0].verified -ne 108 -or $m[0].prepare_ns.n -ne 108 -or
                    $m[0].prepare_process_ns.n -ne 108 -or $m[0].process_ns.n -ne 108 -or $m[0].release_ns.n -ne 108) { $gaps.Add("mf_input/$width/$variant") }
            }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::e5_encoder_selected_and_forced_software')) {
        if (@($records -cmatch '^PERF_LAST phase=mf_sample_release retained=true active=0 release_us=\d+$').Count -ne 1) {
            $gaps.Add('encoder/sample-release')
        }
        foreach ($mode in 'selected software=(true|false)','forced software') {
            $timing = if ($mode -eq 'forced software') { 'encode' } else { 'selection' }
            if (@($records -cmatch "^E5 encoder $mode size=\[[1-9]\d*, [1-9]\d*\] fps=[1-9]\d* pictures=[1-9]\d* ${timing}_ms=\d+$").Count -ne 1) { $gaps.Add("encoder/$timing") }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::e1_gpu_completion_and_fallback')) {
        foreach ($mode in 'Fence','InjectSignalFailure','InjectRegistrationFailure') {
            if (@($records -cmatch "^E1 completion=$mode elapsed_us=\d+ query=S_OK/TRUE$").Count -ne 1) { $gaps.Add("completion/$mode") }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::e1_wgc_transfer_return_resize')) {
        foreach ($generation in 0,1) {
            if (@($records -cmatch "^E1 generation=$generation source_100ns=-?\d+ close_us=\d+$").Count -ne 8) { $gaps.Add("wgc/close/$generation") }
        }
        if (@($records -cmatch '^E1 returned=16 generations=2 max_outstanding=\d+$').Count -ne 1) { $gaps.Add('wgc/returned') }
    }
    if ($ExactTest -and $Name -cmatch '::e(3_wgc_production_handoff|5_wgc_gpu_events)_pixels_and_resize$') {
        $events = $Name.EndsWith('::e5_wgc_gpu_events_pixels_and_resize')
        foreach ($seq in 0..15) {
            $generation = [int]($seq -ge 8)
            if (@($records -cmatch "^E3 generation=$generation image=$seq source_100ns=-?\d+ receipt_qpc=-?\d+$").Count -ne 1) { $gaps.Add("wgc/image/$seq") }
        }
        if (@($records -ceq "E3/E5 events=$($events.ToString().ToLowerInvariant()) images=16").Count -ne 1) { $gaps.Add('wgc/handoff') }
        if ($events -and @($records -cmatch '^E5 WGC readback: map_retries=\d+$').Count -lt 16) { $gaps.Add('wgc/readback') }
    }
    if ($ExactTest -and $Name.EndsWith('::e4_gpu_notification_lifetime')) {
        foreach ($mode in 'RegisteredBeforeFlush','AlreadyCompletedBeforeRegistration','SignalBeforeWait','InjectRegistrationFailure') {
            if (@($records -cmatch "^E4 mode=$mode elapsed_us=\d+ callback_since_prepare_us=\d+ route_wait_us=\d+ callbacks=\d+ fence=\d+ query=S_OK/TRUE pixels=OK$").Count -ne 1 -or
                @($records -ceq "E4 mode=$mode END (resources released)").Count -ne 1) { $gaps.Add("callback/$mode") }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::e5_event_burst_twenty_real_png_worker_and_journal')) {
        foreach ($size in '1920x1080','3000x2000','3840x2160') {
            if (@($records -cmatch "^E5 ${size}: 20/20, original times and pixels, production PNG/journal, elapsed_ms=\d+$").Count -ne 1) { $gaps.Add("burst/$size") }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::repair_non_idr_chain_and_whole_frame_exclusion')) {
        foreach ($fps in 10,30) {
            foreach ($pending in 'false','true') {
                if (@($records -ceq "PERF_LAST phase=mp4_rotation fps=$fps segment=3 pending=$pending expected_identical=true actual_identical=true").Count -ne 1) {
                    $gaps.Add("mp4/$fps/rotation/$pending")
                }
            }
            foreach ($segment in 2,3) {
                if (@($records -ceq "PERF_LAST phase=mp4_index fps=$fps segment=$segment expected_unindexed=true actual_unindexed=true published=false").Count -ne 1) {
                    $gaps.Add("mp4/$fps/index/$segment")
                }
            }
            if (@($records -ceq "PERF_LAST phase=mp4_repaired fps=$fps original=8 verified=7").Count -ne 1) { $gaps.Add("mp4/$fps/pictures") }
            $expectedRows.Add("mp4_repair_fps,$fps,0")
            foreach ($metric in 'mp4_finalize','mp4_release','mp4_sync','mp4_publish') {
                if (@($records -match "^PERF_CSV,mp4_repair_fps,$fps,0,$metric,[1-9]\d*(,\d+){4}$").Count -ne 1) { $gaps.Add("mp4/$fps/$metric") }
            }
        }
    }
    if ($ExactTest -and $Name -match '::e4_production_(completion_slots_and_pixels|failure_preserves_other_registrations)$') {
        $phases = @('gpu_signal','gpu_register','gpu_flush','gpu_ready','gpu_callback_drain','gpu_slot_release')
        $key = 'e4_failure,2,0'
        if ($Name.EndsWith('::e4_production_completion_slots_and_pixels')) {
            if (@($records -cmatch '^PERF_LAST phase=cpu_cancelled_copy reader_done_us=\d+ unmapped_us=\d+$').Count -ne 1) {
                $gaps.Add('e4/cancelled-copy')
            }
            $key = 'e4_slots,6,0'
            if (@($records -cmatch '^E4 readback: map_retries=\d+ map_elapsed_us=\d+$').Count -ne 1) { $gaps.Add('e4/readback') }
            $phases += 'gpu_map','gpu_rows','gpu_unmap'
        }
        # Terminal wait is only measured when teardown finds an unfinished callback.
        $waits = @($records -cmatch "^PERF_CSV,$key,gpu_event_wait,")
        if ($waits.Count -gt 1 -or ($waits.Count -eq 1 -and $waits[0] -cnotmatch "^PERF_CSV,$key,gpu_event_wait,[1-9]\d*(,\d+){4}$")) {
            $gaps.Add("$key/gpu_event_wait")
        }
        $expectedRows.Add($key)
        foreach ($metric in $phases) {
            if (@($records -match "^PERF_CSV,$key,$metric,[1-9]\d*(,\d+){4}$").Count -ne 1) { $gaps.Add("$key/$metric") }
        }
    }
    if ($ExactTest -and $Name.EndsWith('::large_frame_stress_matrix')) {
        if (-not ($records -match '^Stress complete;')) { $gaps.Add('stress_end') }
        $repeats = 1
        if ($env:SCREEN_FIX_STRESS_REPEATS -match '^0*[1-5]$') { $repeats = [int]$env:SCREEN_FIX_STRESS_REPEATS }
        elseif ($env:SCREEN_FIX_STRESS_REPEATS) { $gaps.Add('stress_invalid_repeats') }
        $seconds = 10
        if ($env:SCREEN_FIX_STRESS_SECONDS -match '^0*([1-9]|[1-9]\d|1[01]\d|120)$') { $seconds = [int]$env:SCREEN_FIX_STRESS_SECONDS }
        elseif ($env:SCREEN_FIX_STRESS_SECONDS) { $gaps.Add('stress_invalid_seconds') }
        if (@($records -ceq "PERF_WORKLOAD,version=2,seconds=$seconds,repeats=$repeats,png_codec=native,publication_age=NA_no_session_clock").Count -ne 1) { $gaps.Add('stress_workload') }
        if (@($records -ceq 'PERF_CSV_HEADER,case,size,repeat,phase,n,total_us,p50_us,p95_us,max_us').Count -ne 1) { $gaps.Add('stress_schema') }
        if (@($records -cmatch '^(peak|sustained),').Count -ne (18 * $repeats)) { $gaps.Add('stress_row_count') }
        if (@($records -cmatch '^PERF_COUNTS,stress_').Count -ne (18 * $repeats)) { $gaps.Add('stress_write_counts') }
        if (@($records -cmatch '^Stress complete;').Count -ne 1) { $gaps.Add('stress_final') }
        if (@($records -cmatch '^mode,base_fps,width,height,.*service_max_us$').Count -ne 1) { $gaps.Add('stress_header') }
        foreach ($mode in 'peak','sustained') {
            foreach ($fps in 6,20,60) {
                foreach ($geometry in '1920,1080','3000,2000','3840,2160') {
                    foreach ($repeat in 1..$repeats) {
                        $key = "$mode,$fps,$geometry"
                        $size = $geometry.Replace(',', 'x')
                        $case = "stress_${mode}_$size,$fps,$repeat"
                        $pngCase = "stress_png_${mode}_$size,$fps,$repeat"
                        $expectedRows.Add($case)
                        $expectedRows.Add($pngCase)
                        $rows = @($records -cmatch "^$key(,\d+){6}(,\d+\.\d+){6}(,\d+){4},\d+\.\d+,$repeat(,\d+){2},NA(,\d+){9}$")
                        if ($rows.Count -ne 1) { $gaps.Add("$key/repeat=$repeat"); continue }
                        $fields = $rows[0].Split(',')
                        $rate = if ($mode -eq 'peak') { 20 } else { $fps }
                        $slots = if ($mode -eq 'peak') { 20 } else { $seconds * $fps }
                        if ([long]$fields[4] -ne $rate -or [long]$fields[5] -ne $slots -or
                            [long]$fields[6] + [long]$fields[7] -ne $slots -or
                            [long]$fields[8] + [long]$fields[9] -ne [long]$fields[6]) { $gaps.Add("$case/accounting") }
                        # PNG samples are emitted by the worker after drain. A blocked
                        # poll is not a new wait. Each deferred attempt has one retry.
                        $saved = [long]$fields[8]
                        $writes = @($records -cmatch "^PERF_COUNTS,$case,")
                        if ($writes.Count -ne 1 -or $writes[0] -cnotmatch "^PERF_COUNTS,$case,buffer_bytes=262144,files=$saved,file_bytes=([1-9]\d*),positive_writes=([1-9]\d*)$") {
                            $gaps.Add("$case/write_counts")
                        } elseif ([long]$Matches[2] -lt $saved -or [long]$Matches[2] -gt [long]$Matches[1]) {
                            $gaps.Add("$case/write_balance")
                        }
                        $pending = 0L
                        $pngCounts = @{}
                        $pngTotals = @{}
                        foreach ($line in $records -cmatch "^PERF_CSV,$pngCase,") {
                            $sample = $line.Split(',')
                            if ($sample.Count -ne 10) { $gaps.Add("$pngCase/schema"); continue }
                            $pngCounts[$sample[4]] = [long]$sample[5]
                            $pngTotals[$sample[4]] = [long]$sample[6]
                        }
                        if ($pngCounts.ContainsKey('png_pending_rate')) { $pending = $pngCounts['png_pending_rate'] }
                        foreach ($metric in 'png_after_admit','png_encode','png_convert','png_codec','png_file_io','png_sync','png_write','png_publish') {
                            if ($pngCounts[$metric] -ne $saved) { $gaps.Add("$pngCase/$metric/count") }
                        }
                        if ([long]$pngCounts['png_hash'] -lt $saved) { $gaps.Add("$pngCase/hash_count") }
                        if ([long]$pngCounts['png_attempt'] -ne ($saved + $pending + [long]$fields[25] + [long]$fields[26])) {
                            $gaps.Add("$pngCase/attempt_count")
                        }
                        foreach ($metric in 'png_rate_wait','png_rate_late') {
                            if ([long]$pngCounts[$metric] -ne $pending) { $gaps.Add("$pngCase/$metric/count") }
                        }
                        # Each component is truncated separately to whole microseconds.
                        $rounding = [long]$pngTotals['png_encode'] - [long]$pngTotals['png_convert'] - [long]$pngTotals['png_codec']
                        if ($rounding -lt 0 -or $rounding -gt $saved) { $gaps.Add("$pngCase/encode_partition") }
                        foreach ($phase in 'generate','service','worker_step','harness_sleep') {
                            $samples = @($records -cmatch "^PERF_CSV,$case,$phase,")
                            $na = @($records -ceq "PERF_NA,$case,$phase,no_observations")
                            if ($phase -eq 'harness_sleep' -and !$samples.Count -and $na.Count -eq 1) { continue }
                            if ($samples.Count -ne 1 -or $na.Count) { $gaps.Add("$case/$phase"); continue }
                            $d = $samples[0].Split(',')
                            $at = switch ($phase) { 'generate' { 30 } 'service' { 32 } 'worker_step' { 28 } }
                            if ($null -ne $at -and ($d[6] -ne $fields[$at] -or $d[9] -ne $fields[$at + 1])) { $gaps.Add("$case/$phase/timing") }
                            if (($phase -eq 'generate' -and $d[5] -ne $fields[6]) -or
                                ($phase -eq 'worker_step' -and $d[5] -ne $fields[27])) { $gaps.Add("$case/$phase/count") }
                        }
                        if (@($records -cmatch "^PERF_LAST phase=png_verify mode=$mode size=$size base_fps=$fps repeat=$repeat expected_slots=$slots generated=$($fields[6]) missed=$($fields[7]) saved=$($fields[8]) dropped=$($fields[9]) expected_pending=0 pending=\d+ expected_failed=0 failed=$($fields[26]) actual_new=\d+ feed_drain_us=\d+ peak_budget_us=(6000000|NA)$").Count -ne 1) { $gaps.Add("$case/verify") }
                    }
                }
            }
        }
    }
    if ($expectedRows.Count) {
        Test-PhaseRows $records $expectedRows $gaps
        Test-OrderMetrics $records $expectedRows $corrections $gaps
    }
    } catch { $gaps.Add('malformed_metrics') }
    if ($inventory -and ($ExactTest -or $Name -like 'workspace *')) {
        if ($Code -eq 0 -and $inventory.Items.Values -ccontains 'FAILED') { $gaps.Add('exit_status_mismatch') }
    }
    $status = if ($reason -eq 'none') { 'PASS' } else { 'FAIL' }
    $telemetry = if ($gaps.Count) { 'INCOMPLETE' } else { 'COMPLETE' }
    return [PSCustomObject]@{ Failed = $status -eq 'FAIL'; Status = $status; Reason = $reason
        Telemetry = $telemetry; Gaps = $gaps; Last = $last; Lines = $Lines; Inventory = $inventory }
}

function Test-StageAssessment {
    $prefixGaps = New-Object 'System.Collections.Generic.List[string]'
    $sample = [pscustomobject]@{ checked=3; provenance_opens=1; evidence_opens=1; prefix_hits=1; prefix_captures=2; prefix_fallbacks=1; prefix_us=0 }
    Test-PngPrefixMetrics $sample 'png' $prefixGaps
    if ($prefixGaps.Count) { throw 'Valid PNG prefix counters rejected' }
    $sample.evidence_opens = 2
    Test-PngPrefixMetrics $sample 'png' $prefixGaps
    if ('png/reader_opens' -notin $prefixGaps) { throw 'Repeated PNG evidence open accepted' }
    $sample.evidence_opens = 1
    $sample.prefix_captures = 3
    Test-PngPrefixMetrics $sample 'png' $prefixGaps
    if ('png/prefix_counts' -notin $prefixGaps) { throw 'Inconsistent PNG prefix counters accepted' }
    if ((ConvertTo-SafeCargoLine 'E1 generation=1 source_100ns=22 close_us=9 pixels=abcdef') -cne 'E1 generation=1 source_100ns=22 close_us=9') { throw 'WGC timing redaction failed' }
    $digest = 'ab' * 32
    $vector = "PERF_HASH_VECTOR 1920 1080 0 0 $digest"
    $timing = 'PERF_HASH_US,3840,2160,33177600,96,724000,7540,7860,8020'
    foreach ($line in @($vector, "test fixture ... $vector", "PERF_HASH_VECTOR 3840 2160 7 2 $digest",
            $timing, 'PERF_HASH_US,1920,1080,8294400,96,187000,1900,2010,2110')) {
        if ((ConvertTo-SafeCargoLine $line $true) -cne $line) { throw 'Synthetic hash telemetry rejected' }
    }
    foreach ($line in @("$vector private", $vector.Substring(0, $vector.Length - 1),
            "PERF_HASH_VECTOR 1920 1080 8 0 $digest", "$timing,1", "$timing/path",
            'PERF_HASH_US,3840,2160,8294400,96,1,1,1,1')) {
        if ((ConvertTo-SafeCargoLine $line $true) -cne 'PRIVATE_RECORD_OMITTED') { throw 'Invalid hash telemetry accepted' }
    }
    if ((ConvertTo-SafeCargoLine $vector) -cne 'PRIVATE_RECORD_OMITTED') { throw 'Hash outside fixture accepted' }
    $feed = 'PERF_JOINT_FEED {"image":[1,2,3]}'
    if ((ConvertTo-SafeCargoLine $feed) -cne $feed -or (ConvertTo-SafeCargoLine 'PERF_JOINT_FEED {"image":"private"}') -cne 'PRIVATE_RECORD_OMITTED') { throw 'Joint field redaction failed' }
    foreach ($code in 0,1) {
        foreach ($cut in $false,$true) {
            $summary = if ($code) { 'test result: FAILED. 0 passed; 1 failed;' } else { 'test result: ok. 1 passed; 0 failed;' }
            $lines = @('test fixture ... ok', $summary)
            if (-not $cut) { $lines += "NATIVE_EXIT=$code" }
            $r = Get-StageAssessment 'fixture' $lines $code $false $true $false $false
            if ($r.Failed -ne [bool]$code -or ($r.Telemetry -eq 'INCOMPLETE') -ne $cut) { throw "Outcome check failed: exit=$code cut=$cut" }
        }
    }
    $marker = '1.000000 t_us=1 [session-controller] session: phase Starting -> Recording opened=AdmissionBoundary { epoch: AdmissionEpoch(1), qpc: QpcTick(10), time: SessionTimeUs(0) } qpc_frequency=10000000'
    if ((ConvertTo-SafeCargoLine $marker) -cne $marker -or (ConvertTo-SafeCargoLine "$marker private") -cne 'PRIVATE_RECORD_OMITTED') {
        throw 'Invalid Start clock filtering'
    }
    $closed = @('stop: phase=record_begin qpc=QpcTick(2)', 'stop: phase=admission_closed sampled=true stop=Some(AdmissionBoundary) closed=None', 'NATIVE_EXIT=0')
    $r = Get-StageAssessment 'fixture' $closed 0 $false $false $false $false
    if ($r.Failed -or 'start_clock' -notin $r.Gaps) { throw 'Missing Start clock accepted' }
    $r = Get-StageAssessment 'fixture' (@($marker) + $closed) 0 $false $false $false $false
    if ('start_clock' -in $r.Gaps) { throw 'Delivered Start clock missing' }
    foreach ($case in @('compare_begin','preliminary_begin','png_cleanup_begin')) {
        $key = switch ($case) {
            'compare_begin' { 'stop/decision' }
            'preliminary_begin' { 'stop/preliminary/unfinished' }
            'png_cleanup_begin' { 'stop/png_inventory' }
        }
        $partial = @('stop: phase=record_begin qpc=QpcTick(2)', "stop: phase=$case qpc=QpcTick(3)", 'NATIVE_EXIT=0')
        $r = Get-StageAssessment 'fixture' $partial 0 $false $false $false $false
        if ($r.Failed -or $key -notin $r.Gaps) { throw "Partial correction accepted $case" }
    }
    $name = 'fixture::fifo_transport_matrix'
    $r = Get-StageAssessment $name @("test $name ... ok", 'test result: ok. 1 passed; 0 failed;', 'NATIVE_EXIT=0') 0 $false $true $false $false
    if ($r.Failed -or 'transport_rows' -notin $r.Gaps) { throw 'Missing FIFO series accepted' }
    $name = 'fixture::large_frame_stress_matrix'
    $r = Get-StageAssessment $name @("test $name ... ok", 'test result: ok. 1 passed; 0 failed;', 'NATIVE_EXIT=0') 0 $false $true $false $false
    if ($r.Failed -or 'stress_workload' -notin $r.Gaps -or 'stress_write_counts' -notin $r.Gaps -or 'stress_peak_1920x1080,6,1/metrics_end' -notin $r.Gaps -or
        'stress_png_peak_1920x1080,6,1/metrics_end' -notin $r.Gaps) { throw 'Missing stress series accepted' }
    $r = Get-StageAssessment 'fixture' @() -1 $false $true $true $true
    if ($r.Reason -ne 'nonzero_exit' -or $r.Telemetry -ne 'INCOMPLETE') { throw 'Crash cause lost' }
    $r = Get-StageAssessment 'fixture' @('PERF_LAST phase=map') -1 $true $true $false $false
    if ($r.Reason -ne 'timeout' -or $r.Last -ne 'PERF_LAST phase=map') { throw 'Timeout phase lost' }
    $r = Get-StageAssessment 'fixture' @('lost_lines=1','NATIVE_EXIT=0') 0 $false $false $true $false
    if ($r.Failed -or 'lost_lines' -notin $r.Gaps -or 'summary_write_failed' -notin $r.Gaps) { throw 'Log failure lost' }
    $lines = foreach ($size in 10,100,1000,5000) {
        foreach ($phase in 'feed','cold_adoption','warm_video_permission','warm_adoption','append_one_and_adopt','late_invalidation','full_reference_check') {
            if ($phase -ne 'feed' -or $size -ne 100) { "PERF phase=$phase history=$size n=1 total_us=1 p50_us=1 p95_us=1 max_us=1" }
        }
    }
    $lines += 'PERF_EVIDENCE_LAYOUT raw=1 command=2 queued=2 timing_extra=0 capacity=10000 batch=256 queue_payload=20000 batch_payload=0 sender_handle=1 receiver_handle=1 shared=1 senders=1 allocator_overhead=NA_not_exposed'
    foreach ($size in 10,100,1000,5000) {
        $lines += "PERF history=$size burst=$size intermediate_prefixes=0 prefix_wait_us=NA"
        $lines += "PERF history=$size before_seal_report_us=0"
        $lines += "PERF_LAST phase=before_evidence_seal history=$size"
        $lines += "PERF_HISTORY_SEAL history=$size revision=$size bytes=$size prefix_rows=$size prefix_bytes=$size"
    }
    $name = 'fixture::history_performance_stress_matrix'
    $footer = @('test result: ok. 1 passed; 0 failed;', 'NATIVE_EXIT=0')
    $disabled = @("test $name ... PERF history_diagnostics dev_log=false sink=disabled counters=NA")
    $r = Get-StageAssessment "$name without dev-log" ($disabled + $lines + $footer) 0 $false $true $false $false
    if ($r.Failed -or $r.Gaps.Count -ne 1 -or $r.Gaps[0] -ne 'history/100/feed') { throw 'Missing phase not isolated' }
    $lines += 'PERF phase=feed history=100 n=1 total_us=1 p50_us=1 p95_us=1 max_us=1'
    $r = Get-StageAssessment "$name without dev-log" ($disabled + $lines + $footer) 0 $false $true $false $false
    if ($r.Failed -or $r.Telemetry -ne 'COMPLETE') { throw 'Disabled sink requires no footer' }
    $wrongLayout = $lines -replace 'queue_payload=20000 ', 'queue_payload=19999 '
    $r = Get-StageAssessment "$name without dev-log" ($disabled + $wrongLayout + $footer) 0 $false $true $false $false
    if ($r.Telemetry -eq 'COMPLETE') { throw 'Invalid FIFO allocation accepted' }
    $enabled = @("test $name ... PERF history_diagnostics dev_log=true sink=fixture_file counters=owner_timing",
        'devlog: evicted_lines=0 transport=Counts', 'log_io: calls=2 window_us=1 failed_lines=0')
    $enabled += 'owner_timing: window_us=1 order_sort=1/1/1@0,0,0:1,0,0,0~0,1 order_resolve=1/1/1@0,0,0:1,0,0,0~0,1'
    $enabled += @('evidence_io: final=true capacity=10000 initial_depth=0 depth=0 peak=1 merged=0 append_received=1 append_age_max_us=1 prefix_received=1 prefix_age_max_us=1 written_revision=1 bytes=1 synced_revision=None batches=1 max_batch=1 append_us=1 prefix_us=1 buffered_requests=1 disk_requests=0 reused=0 unread_replies=0',
        'evidence_seal: result=ok revision=1 buffered_flushes=1 disk_syncs=1 disk_max_us=1') * 4
    foreach ($size in 10,100,1000,5000) {
        $rawRows = 2 * $size
        $enabled += 'PERF_ORDER {"case":"history","size":' + $size + ',"repeat":0,"metrics":{"source_sorts":2,"start_sorts":1,"end_sorts":1,"other_sorts":0,"source_rows":' + $rawRows + ',"sort_rows":' + $rawRows + ',"merged_rows":0,"merge_passes":0,"sort_files":4,"sort_bytes":12,"sort_us":1,"resolved":2,"empty_source":0,"input_rows":' + $rawRows + ',"output_rows":0,"resolve_files":2,"resolve_bytes":0,"start_reused":1,"end_reused":1,"end_shared":0,"missing_bytes":0,"errors":0}}'
        $enabled += "PERF_CSV,history,$size,0,order_sort,4,4,1,1,1"
        $enabled += "PERF_CSV,history,$size,0,order_resolve,2,2,1,1,1"
        $enabled += "PERF_METRICS_END,history,$size,0,total_rows=2,phase_rows=0,samples=6"
        foreach ($kind in 'source','source','resolved-start','resolved-end') {
            $enabled += "approval_repair: action=sort kind=$kind rows=$size merged_rows=0 passes=0 temporary_files=1 temporary_bytes=Some(3) sort_us=1 elapsed_us=1"
        }
        foreach ($reuse in 'true','false') {
            $enabled += "approval_repair: action=resolve revision=$size input_rows=$size output_rows=0 temporary_files=1 temporary_bytes=Some(0) start_reused=$reuse end_reused=$reuse end_shared=false"
        }
    }
    $r = Get-StageAssessment $name ($enabled + $lines + $footer) 0 $false $true $false $false 'fixture'
    if ($r.Failed -or $r.Gaps.Count -ne 1 -or $r.Gaps[0] -ne 'devlog_end') { throw 'Missing devlog end not detected' }
    $end = 'devlog_end: run_id=fixture lost_lines=0 failed_lines=0 submitted=1 received=1 remaining=0'
    $r = Get-StageAssessment $name ($enabled + $lines + $end + $footer) 0 $false $true $false $false 'fixture'
    if ($r.Failed -or $r.Telemetry -ne 'COMPLETE') { throw 'Complete sink rejected' }
    foreach ($missing in 'sort','resolve') {
        $damaged = @($enabled -replace "action=$missing (.*)temporary_bytes=Some", ("action=$missing " + '$1lost_bytes=Some'))
        $r = Get-StageAssessment $name ($damaged + $lines + $end + $footer) 0 $false $true $false $false 'fixture'
        if ($r.Failed -or "orders/${missing}_log" -notin $r.Gaps) { throw 'Missing order bytes not detected' }
    }
    $damaged = @($enabled -notmatch '^PERF_ORDER .*"size":100,')
    $r = Get-StageAssessment $name ($damaged + $lines + $end + $footer) 0 $false $true $false $false 'fixture'
    if ($r.Failed -or 'history,100,0/orders_missing' -notin $r.Gaps) { throw 'Missing order report not detected' }
    $name = 'fixture::registration_dependency_stress_matrix'
    $r = Get-StageAssessment $name (@("test $name ... ok",'PERF_COUNTS,register_distinct,1,0,unique_sources=1,confirmed_rows=1') + $footer) 0 $false $true $false $false
    if ($r.Failed -or 'register_distinct,1,0/video_register' -notin $r.Gaps) { throw 'Missing registration timing not detected' }
    $name = 'fixture::joint_capture_registration_4k_stress'
    $r = Get-StageAssessment $name (@("test $name ... ok") + $footer) 0 $false $true $false $false
    if ($r.Failed -or 'PERF_JOINT_CODEC/count' -notin $r.Gaps -or 'PERF_JOINT_INPUT/count' -notin $r.Gaps) {
        throw 'Missing joint H.264 and Input reports not detected'
    }
    $name = 'fixture::joint_capture_registration_stress'
    $r = Get-StageAssessment $name (@("test $name ... ok",'PERF_JOINT {"case":"joint","repeat":0}') + $footer) 0 $false $true $false $false
    if ($r.Failed -or 'PERF_JOINT/generated' -notin $r.Gaps) { throw 'Missing joint count not detected' }
    $r = Get-StageAssessment $name (@("test $name ... ok",'PERF_ENV {"case":"joint","repeat":0}') + $footer) 0 $false $true $false $false
    if ($r.Failed -or 'joint_png,600,0/correction' -notin $r.Gaps) { throw 'Missing correction report not detected' }
    $broken = @("test $name ... FAILED",'PERF_JOINT {"case":','test result: FAILED. 0 passed; 1 failed;', 'NATIVE_EXIT=101')
    $r = Get-StageAssessment $name $broken 101 $false $true $false $false
    if ($r.Reason -ne 'nonzero_exit' -or 'PERF_JOINT/invalid_json' -notin $r.Gaps) { throw 'Broken JSON hid process cause' }
    $name = 'fixture::repair_non_idr_chain_and_whole_frame_exclusion'
    $lines = @("test $name ... ok")
    foreach ($fps in 10,30) {
        $lines += "PERF_METRICS_END,mp4_repair_fps,$fps,0,total_rows=4,phase_rows=0,samples=4"
        foreach ($metric in 'mp4_finalize','mp4_release','mp4_sync','mp4_publish') {
            if ($fps -ne 30 -or $metric -ne 'mp4_sync') { $lines += "PERF_CSV,mp4_repair_fps,$fps,0,$metric,1,1,1,1,1" }
        }
    }
    $r = Get-StageAssessment $name ($lines + $footer) 0 $false $true $false $false
    if ($r.Failed -or 'mp4/30/mp4_sync' -notin $r.Gaps -or 'mp4_repair_fps,30,0/metrics_count' -notin $r.Gaps) { throw 'Missing MP4 sync not isolated' }
    $lines += 'PERF_CSV,mp4_repair_fps,30,0,mp4_sync,1,1,1,1,1'
    $r = Get-StageAssessment $name (@($lines -notmatch 'METRICS_END,mp4_repair_fps,30,') + $footer) 0 $false $true $false $false
    if ($r.Failed -or 'mp4_repair_fps,30,0/metrics_end' -notin $r.Gaps) { throw 'Missing repeat footer accepted' }
    $lines += 'PERF_CSV,mp4_repair_fps,30,0,bad,999999999999999999999999999999999999,0,0,0,0'
    $r = Get-StageAssessment $name ($lines + $footer) 0 $false $true $false $false
    if ($r.Failed -or 'malformed_metrics' -notin $r.Gaps) { throw 'Numeric overflow changed test outcome' }
}

function Invoke-CargoStage([string]$Name, [string]$Command, [switch]$ExactTest) {
    $hashFixture = $ExactTest.IsPresent -and $Name -ceq 'platform::windows::still_png::hash_tests::r17_png_hash_comparison'
    $script:stageNumber++
    $stageLog = Join-Path $run ('{0:D3}.log' -f $script:stageNumber)
    $stageCmd = Join-Path $run ('{0:D3}.cmd' -f $script:stageNumber)
    Write-RunLog ("BEGIN {0} {1:o}" -f $Name, (Get-Date))
    Write-RunLog $Command
    $devLogMode = if ($Command -match '(?:^|[, /])(?:screen-fix-core/|screen-fix/)?dev-log(?:[, ]|$)') { 'enabled' } else { 'disabled' }
    Write-RunLog "MODE profile=release dev_log=$devLogMode"
    if ($ExactTest) {
        Write-RunLog "SCENARIO test=$Name duration=process_ms repeat=1_or_metric_row codec_fps_geometry=per_fixture_or_NA_for_nonmedia"
    }
    $env:SCREEN_FIX_RUN_ID = "$runId-$stageNumber"
    Write-RunLog "Native output: $(Split-Path -Leaf $stageLog) run_id=$env:SCREEN_FIX_RUN_ID"
    $relativeCmd = Join-Path $runId (Split-Path -Leaf $stageCmd)
    # Keep cmd's exit code independent of collection. Unfiltered native output
    # never enters a file, including during timeout and host interruption.
    @('@echo off', ($Command + ' 2>&1'), 'set "stage_exit=%errorlevel%"',
        'echo NATIVE_EXIT=%stage_exit%', 'exit /b %stage_exit%') |
        Set-Content -LiteralPath $stageCmd -Encoding ASCII
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo.FileName = $env:ComSpec
    $process.StartInfo.Arguments = '/d /s /c ""' + $relativeCmd + '""'
    $process.StartInfo.WorkingDirectory = $project
    $process.StartInfo.UseShellExecute = $false
    $process.StartInfo.RedirectStandardOutput = $true
    $process.StartInfo.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
    $timedOut = $false
    $readFailed = $false
    $stageWriteFailed = $false
    $writer = $null
    $code = $null
    $safeLines = New-Object 'System.Collections.Generic.List[string]'
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $collectMs = 0L
    try {
        try {
            $writer = [IO.StreamWriter]::new($stageLog, $false, $logEncoding)
            $writer.AutoFlush = $true
        } catch { $stageWriteFailed = $true }
        try {
            if (-not $process.Start()) { throw 'No native process started.' }
        } catch {
            Write-RunLog "STAGE_RESULT status=FAIL reason=start_failed telemetry=INCOMPLETE last=unavailable exit=unknown name=$Name run_id=$env:SCREEN_FIX_RUN_ID"
            throw
        }
        $buffer = New-Object 'char[]' 8192
        $tail = ''
        $pending = $process.StandardOutput.ReadAsync($buffer, 0, $buffer.Length)
        $nextProgress = 250
        while ($null -ne $pending -or -not $process.HasExited) {
            if ($null -ne $pending) {
                try {
                    if ($pending.Wait(100)) {
                        $count = $pending.Result
                        $pending = $null
                        if ($count -eq 0) {
                            if ($tail.Length) { $readFailed = $true; $safeLines.Add('TRUNCATED_LINE') }
                            continue
                        }
                        $parts = ($tail + [string]::new($buffer, 0, $count)).Split([char]10)
                        $tail = $parts[-1]
                        $pending = $process.StandardOutput.ReadAsync($buffer, 0, $buffer.Length)
                        $before = $watch.ElapsedMilliseconds
                        for ($row = 0; $row -lt $parts.Length - 1; $row++) {
                            $native = $parts[$row].TrimEnd([char]13)
                            try { $safe = ConvertTo-SafeCargoLine $native $hashFixture }
                            catch { $readFailed = $true; $safe = 'COLLECTION_ERROR' }
                            if ($safe) {
                                $safeLines.Add($safe)
                                if ($null -ne $writer -and -not $stageWriteFailed) {
                                    try { $writer.WriteLine($safe) } catch { $stageWriteFailed = $true }
                                }
                            }
                        }
                        $collectMs += $watch.ElapsedMilliseconds - $before
                    }
                } catch {
                    $readFailed = $true
                    $pending = $null
                    $process.StandardOutput.Close()
                }
            } else { $null = $process.WaitForExit(100) }
            if ($watch.Elapsed.TotalSeconds -ge $StageTimeoutSeconds) {
                if ($process.HasExited) {
                    if ($null -ne $pending) { $readFailed = $true }
                    break
                }
                $timedOut = $true
                & "$env:SystemRoot\System32\taskkill.exe" /PID $process.Id /T /F | Out-Null
                if (-not $process.WaitForExit(10000)) {
                    $state = Get-StageAssessment 'timeout' ($safeLines.ToArray()) $null $true $ExactTest.IsPresent $stageWriteFailed $readFailed
                    Write-RunLog "STAGE_RESULT status=FAIL reason=timeout telemetry=INCOMPLETE last=$($state.Last) exit=unknown name=$Name"
                    throw "Could not stop timed-out stage $Name; refusing overlapping GPU tests."
                }
            }
            if ($watch.ElapsedMilliseconds -ge $nextProgress) {
                Write-Progress -Activity $Name -Status ("Elapsed {0:N0}s" -f $watch.Elapsed.TotalSeconds)
                $nextProgress = $watch.ElapsedMilliseconds + 250
            }
        }
        $code = $process.ExitCode
    } finally {
        $watch.Stop()
        if ($null -ne $writer) {
            try { $writer.Dispose() } catch { $stageWriteFailed = $true }
        }
        try { $process.StandardOutput.Close() } catch { $readFailed = $true }
        $process.Dispose()
        Write-Progress -Activity $Name -Completed
    }
    $lines = $safeLines.ToArray()
    if (-not $stageWriteFailed) {
        try {
            $persisted = [IO.File]::ReadAllLines($stageLog, $logEncoding)
            if ($persisted.Length -ne $lines.Length) { $readFailed = $true }
            else {
                for ($i = 0; $i -lt $lines.Length; $i++) {
                    if ($persisted[$i] -cne $lines[$i]) { $readFailed = $true; break }
                }
            }
        } catch { $readFailed = $true }
    }
    if ($stageWriteFailed) { Write-RunLog 'Native stage log write failed.' }
    foreach ($safe in $lines) { Write-RunLog $safe }
    Write-RunLog "COLLECTION filter_and_write_ms=$collectMs"
    $hex = if ($null -eq $code) { "unknown" } else { "0x{0:X8}" -f [int32]$code }
    Write-RunLog ("END {0} exit={1} hex={2} timed_out={3} {4:o} process_ms={5}" -f $Name, $code, $hex, $timedOut, (Get-Date), $watch.ElapsedMilliseconds)
    $expectedModule = if ($Command -match ' -p screen-fix-native-observation ') { 'screen_fix_native_observation' } else { 'screen_fix_core' }
    try { $state = Get-StageAssessment $Name $lines $code $timedOut $ExactTest.IsPresent $script:logFailed $readFailed $env:SCREEN_FIX_RUN_ID $expectedModule }
    catch {
        # A malformed metric must not replace the primary process failure.
        $state = Get-StageAssessment 'unparsed' $lines $code $timedOut $ExactTest.IsPresent $script:logFailed $readFailed
        $state.Telemetry = 'INCOMPLETE'
        $state.Gaps.Add('malformed_metrics')
    }
    if ($stageWriteFailed) { $state.Telemetry = 'INCOMPLETE'; $state.Gaps.Add('native_write_failed') }
    if ($Name -like 'workspace *' -and -not $state.Inventory) { $blocked.Add("inventory_unavailable/$Name") }
    if ($state.Telemetry -eq 'INCOMPLETE') { $script:incompleteStages++ }
    Write-RunLog ("STAGE_RESULT status={0} reason={1} name={2} telemetry={3} last={4} gaps=[{5}] run_id={6}" -f $state.Status, $state.Reason, $Name, $state.Telemetry, $state.Last, ($state.Gaps -join ';'), $env:SCREEN_FIX_RUN_ID)
    if ($ExactTest) {
        if ('test_identity' -in $state.Gaps -or -not $state.Inventory) { $blocked.Add("identity/$Name") }
        $identity = if ('test_identity' -in $state.Gaps -or -not $state.Inventory) { 'unknown' } else { 'observed' }
        Write-RunLog "EXECUTION test=$Name identity=$identity run_id=$env:SCREEN_FIX_RUN_ID"
    }
    if ($state.Failed) {
        $script:failedStages++
        $failures.Add("$Name (reason=$($state.Reason), exit=$code, timeout=$timedOut)")
    }
    return $state
}
Push-Location $project
try {
    Write-RunLog ("START {0:o} PowerShell={1}" -f (Get-Date), $PSVersionTable.PSVersion)
    Test-StageAssessment
    if ($CompareWake) {
        # Rebuild both ends of the versioned IPC before running the live comparison.
        & cargo.exe build --release --features dev-log -p screen-fix -p screen-fix-input-helper
        if ($LASTEXITCODE -ne 0) { throw "Recorder/helper build failed ($LASTEXITCODE)" }
        & (Join-Path $PSScriptRoot 'test-r17-joint.ps1') -CompareWake -Log (Join-Path $run 'input-wake.log')
    }
    try {
        $cpu = @(Get-CimInstance Win32_Processor | ForEach-Object { $_.Name })
        $gpu = @(Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) driver=$($_.DriverVersion)" })
        Add-Type -AssemblyName System.Windows.Forms
        $screens = @([System.Windows.Forms.Screen]::AllScreens | ForEach-Object { "$($_.Bounds.Width)x$($_.Bounds.Height)" })
        $passportComplete = ($cpu.Count -gt 0 -and $gpu.Count -gt 0 -and $screens.Count -gt 0 -and
            -not ($gpu -match '^\s*driver=|driver=\s*$') -and -not ($cpu -match '^\s*$') -and
            -not ($screens -notmatch '^[1-9]\d*x[1-9]\d*$'))
        if (-not $passportComplete) { Write-RunLog 'HOST_GAP reason=cpu_gpu_driver_or_geometry_missing' }
        Write-RunLog ("HOST run_id={0} windows={1} cpu={2} gpu={3} monitors={4} geometry={5}" -f $runId, [Environment]::OSVersion.Version, ($cpu -join ','), ($gpu -join ','), $screens.Count, ($screens -join ','))
    } catch { Write-RunLog "HOST run_id=$runId unavailable=$($_.Exception.GetType().Name)" }
    $sourceFingerprint = Get-SourceFingerprint
    Write-RunLog "SOURCE $sourceFingerprint"
    $seconds = if (-not $env:SCREEN_FIX_STRESS_SECONDS) { '10' } elseif ($env:SCREEN_FIX_STRESS_SECONDS -match '^[0-9]+$') { $env:SCREEN_FIX_STRESS_SECONDS } else { 'invalid' }
    $repeats = if (-not $env:SCREEN_FIX_STRESS_REPEATS) { '1' } elseif ($env:SCREEN_FIX_STRESS_REPEATS -match '^[0-9]+$') { $env:SCREEN_FIX_STRESS_REPEATS } else { 'invalid' }
    Write-RunLog "WORKLOAD stress=$Stress seconds=$seconds repeats=$repeats"
    Write-RunLog 'Requires an interactive Windows desktop, D3D11 and Media Foundation. Hardware tests run in isolated processes.'
    $ignoredWorkspace = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $ignoredPlanned = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($mode in 'without dev-log','with dev-log') {
        $base = 'cargo test --workspace --release --no-fail-fast'
        if ($mode -eq 'with dev-log') { $base += ' --features screen-fix-core/dev-log,screen-fix/dev-log' }
        $all = Invoke-CargoStage "discover workspace $mode" ($base + ' -- --list')
        $ignored = Invoke-CargoStage "discover ignored workspace $mode" ($base + ' -- --ignored --list')
        $workspacePlan = $null
        if ($all.Inventory -and $ignored.Inventory) {
            $workspacePlan = [PSCustomObject]@{ All=$all.Inventory; Ignored=$ignored.Inventory }
            foreach ($target in $all.Inventory.Targets) {
                if (-not $ignored.Inventory.Targets.Contains($target)) { $blocked.Add("ignored_target_missing/$mode/$target") }
            }
            foreach ($target in $ignored.Inventory.Targets) {
                if (-not $all.Inventory.Targets.Contains($target)) { $blocked.Add("ignored_target_extra/$mode/$target") }
            }
            foreach ($id in $ignored.Inventory.Items.Keys) {
                # Target hashes depend on selected features and --workspace.
                # Preserve the crate and complete test path across those builds.
                $null = $ignoredWorkspace.Add(($id -creplace '-[0-9a-f]+/', '/'))
                if (-not $all.Inventory.Items.ContainsKey($id)) { $blocked.Add("ignored_test_unknown/$mode/$id") }
            }
            foreach ($id in $all.Inventory.Items.Keys) {
                Write-RunLog "DISCOVERED_TEST mode=$mode test=$id"
                if ($ignored.Inventory.Items.ContainsKey($id)) { Write-RunLog "SKIP mode=$mode test=$id reason=ignored_by_libtest" }
                else { Write-RunLog "PLANNED mode=$mode test=$id" }
            }
        }
        if ($all.Failed -or $ignored.Failed -or $all.Gaps.Count -or $ignored.Gaps.Count -or -not $workspacePlan) {
            $blocked.Add("workspace discovery $mode")
            Write-RunLog "BLOCKED group=workspace_inventory mode=$mode reason=incomplete_discovery"
        }
        # A failed discovery must not suppress the original workspace run.
        $observed = Invoke-CargoStage "workspace $mode" ($base + ' -- --nocapture --test-threads=1')
        if ($observed.Inventory) {
            foreach ($entry in $observed.Inventory.Items.GetEnumerator()) {
                Write-RunLog "EXECUTION mode=$mode test=$($entry.Key) status=$($entry.Value)"
            }
        }
        foreach ($gap in $observed.Gaps) {
            if ($gap -match '^(missing_summary|missing_target|execution_total|identity|missing_result|target_missing|target_extra|not_observed|status|unexpected|workspace_plan_missing)') {
                $blocked.Add("$mode/$gap")
                Write-RunLog "BLOCKED mode=$mode reason=$gap"
            }
        }
    }
    $null = Invoke-CargoStage 'recorder build' 'cargo build --release -p screen-fix --features dev-log'
    # All currently ignored fixtures belong to these two library targets.
    # Discovery avoids silent omissions when a fixture is renamed or added.
    foreach ($target in @(
        'cargo test -p screen-fix-core --release --lib --features dev-log',
        'cargo test -p screen-fix-native-observation --release --lib --features context'
    )) {
        $listed = Invoke-CargoStage "discover ignored: $target" ($target + ' -- --ignored --list')
        if ($listed.Failed -or $listed.Gaps.Count -or -not $listed.Inventory) {
            $blocked.Add($target)
            Write-RunLog ("BLOCKED group={0} reason=discovery_failed cause={1} test_count=unknown" -f $target, $listed.Reason)
            if ($listed.Failed) { continue }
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
            $crate = if ($target -match ' -p screen-fix-core ') { 'screen_fix_core' } else { 'screen_fix_native_observation' }
            $id = "$crate/$name"
            if (-not $ignoredPlanned.Add($id)) { $blocked.Add("duplicate_ignored/$id") }
            Write-RunLog "DISCOVERED_TEST group=$target test=$name"
            if (-not $Stress -and ($name.EndsWith('::r17_scroll_248_4k') -or $name.EndsWith('::large_frame_stress_matrix') -or $name.EndsWith('::gpu_stage_stress_matrix') -or $name.EndsWith('::gpu_map_comparison') -or $name.EndsWith('::gpu_nv12_map_comparison') -or $name.EndsWith('::gpu_nv12_copy_comparison') -or $name.EndsWith('::mf_nv12_input_comparison') -or $name.EndsWith('::mf_nv12_handoff_and_reuse') -or $name.EndsWith('::mf_nv12_pending_comparison') -or $name.EndsWith('::mf_nv12_recording_comparison') -or $name.EndsWith('::history_performance_stress_matrix') -or $name.EndsWith('::registration_dependency_stress_matrix') -or $name.EndsWith('::png_live_correction_stress_matrix') -or $name.EndsWith('::joint_capture_registration_stress') -or $name.EndsWith('::joint_capture_registration_4k_stress'))) {
                $skipped.Add($name)
                Write-RunLog "SKIP $name (enable -Stress; minutes, about 1 GiB RAM and substantial disk writes)"
                continue
            }
            Write-RunLog "PLANNED group=$target test=$name"
            $null = Invoke-CargoStage $name ($target + ' ' + $name + ' -- --exact --ignored --nocapture --test-threads=1') -ExactTest
            if (($Stress -and $name.EndsWith('::history_performance_stress_matrix')) -or $name.EndsWith('::fifo_transport_matrix')) {
                Write-RunLog "PLANNED group=screen-fix-core test=$name dev_log=disabled"
                $null = Invoke-CargoStage ($name + ' without dev-log') (
                    'cargo test -p screen-fix-core --release --lib --no-default-features ' + $name + ' -- --exact --ignored --nocapture --test-threads=1') -ExactTest
            }
        }
    }
    foreach ($id in $ignoredWorkspace) {
        if (-not $ignoredPlanned.Contains($id)) { $blocked.Add("ignored_unplanned/$id") }
    }
    foreach ($id in $ignoredPlanned) {
        if (-not $ignoredWorkspace.Contains($id)) { $blocked.Add("ignored_unmatched/$id") }
    }
    $finalFingerprint = Get-SourceFingerprint
    Write-RunLog "SOURCE_END $finalFingerprint"
    if ($finalFingerprint -ne $sourceFingerprint) { $failures.Add('Source changed during the matrix; results do not identify one source revision.') }

    foreach ($group in $blocked) { Write-RunLog "COVERAGE_GAP $group" }
    foreach ($failure in $failures) { Write-RunLog "FAILED: $failure" }
    # Complete means the full matrix passed, not merely that every launched
    # process ended. A blocked group has unknown cardinality; never count it as zero tests.
    $complete = ($failures.Count -eq 0 -and $blocked.Count -eq 0 -and $skipped.Count -eq 0 -and -not $script:logFailed)
    Write-RunLog ("COVERAGE stages={0} passed_stages={1} failed_stages={2} failure_records={3} blocked_groups={4} skipped_tests={5} coverage_complete={6}" -f $stageNumber, ($stageNumber - $failedStages), $failedStages, $failures.Count, $blocked.Count, $skipped.Count, $complete.ToString().ToLowerInvariant())
    $coverageWritten = $true
    if ($failures.Count -gt 0) { throw "$($failures.Count) failure record(s); $failedStages failed stage(s), $($blocked.Count) blocked group(s); see FAILED/BLOCKED entries and native logs." }

    if ($skipped.Count -gt 0) { Write-RunLog 'RESULT PASS (selected matrix; stress explicitly skipped)' }
    elseif ($blocked.Count) { Write-RunLog 'RESULT PASS (executed tests only, coverage incomplete)' }
    else { Write-RunLog 'RESULT PASS (full current test matrix)' }
    $interrupted = $false
} catch {
    if (-not $coverageWritten) {
        Write-RunLog "COVERAGE coverage_complete=false interrupted=true remaining_tests=unknown"
    }
    Write-RunLog ("RESULT FAIL class=" + $_.Exception.GetType().Name)
    throw
} finally {
    $env:SCREEN_FIX_RUN_ID = $originalRunId
    $telemetry = if ($incompleteStages -or $logFailed -or -not $passportComplete -or
            -not $coverageWritten -or $blocked.Count -or $sourceFingerprint -ne $finalFingerprint) { 'INCOMPLETE' } else { 'COMPLETE' }
    # Eligibility for the full comparison is stricter than successful execution
    # of the explicitly selected tests. Only a persisted FINISH can qualify.
    $eligible = $telemetry -eq 'COMPLETE' -and $complete -and -not $interrupted -and $Stress.IsPresent
    Write-RunLog ("FINISH {0:o} telemetry={1} incomplete_stages={2} host_complete={3} log_failed={4} full_measurement_eligible={5}" -f (Get-Date), $telemetry, $incompleteStages, $passportComplete, $logFailed, $eligible.ToString().ToLowerInvariant())
    Pop-Location
    Write-Host "Log: $runId.log"
    # Preserve the original exception, even if FINISH itself could not be saved.
    if ($script:logFailed) {
        Write-Host "TELEMETRY INCOMPLETE: summary log write failed. Native stage logs: $runId" -ForegroundColor Red
        if (-not $interrupted) { throw 'Summary log incomplete.' }
    }
}
