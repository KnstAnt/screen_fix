[CmdletBinding()]
param([switch]$Native,[string]$Log,[ValidateSet('Current','Gate','Control','Both')][string[]]$Modes=@('Current','Gate','Control','Both'))
$ErrorActionPreference='Stop'
$root=Split-Path -Parent $PSScriptRoot
$assets=Join-Path $PSScriptRoot 'r17-publication'
$target=Join-Path $root 'target\r17-publication'
$work=Join-Path ([System.IO.Path]::GetTempPath()) ('sfpub-'+[guid]::NewGuid().ToString('N'))
if (!$Log) { if ($Native) { $Log='publication-live.log' } else { $Log='publication-tests.log' } }
$path=$ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Log)
$utf8=[Text.UTF8Encoding]::new($false)
$prev=$env:SCREEN_FIX_R17_PUBLICATION
$writer=[IO.StreamWriter]::new($path,$true,$utf8)
$writer.AutoFlush=$true
function Write-PubLine([string]$Line) {
    $writer.WriteLine($Line)
    Write-Host $Line
}
function Invoke-PubCommand([string]$Exe,[string[]]$Arguments) {
    $ErrorActionPreference='Continue'
    Write-PubLine "$Exe $($Arguments -join ' ')"
    & $Exe @Arguments 2>&1 | ForEach-Object {
        $line=[string]$_
        if ($line -match 'phase=publication_live') { $script:metrics.Add($line) }
        if ($line -match 'test result: ok\. (\d+) passed') { $script:passed=[int]$Matches[1] }
        Write-PubLine $line
    }
    $code=$LASTEXITCODE
    if ($code -ne 0) { throw "$Exe exit code $code" }
}
try {
    Write-PubLine "R17 publication $(Get-Date -Format o) Log=$path"
    $cargo=(Get-Command cargo.exe -CommandType Application | Select-Object -First 1).Source
    $git=(Get-Command git.exe -CommandType Application | Select-Object -First 1).Source
    $script:metrics=[Collections.Generic.List[string]]::new()
    $env:SCREEN_FIX_R17_PUBLICATION='Current'
    [void][IO.Directory]::CreateDirectory($work)
    foreach ($item in 'core','ui','protocol','deploy','Cargo.toml','Cargo.lock') {
        Copy-Item -LiteralPath (Join-Path $root $item) -Destination $work -Recurse
    }
    Push-Location $work
    try {
        $patch=[IO.File]::ReadAllText((Join-Path $assets 'experiment.patch')).Replace("`r`n","`n")
        [IO.File]::WriteAllText((Join-Path $work 'experiment.patch'),$patch,$utf8)
        foreach ($m in [regex]::Matches($patch,'(?m)^--- a/(core/src/[a-z_/.]+\.rs)$')) {
            $file=Join-Path $work $m.Groups[1].Value
            [IO.File]::WriteAllText($file,[IO.File]::ReadAllText($file).Replace("`r`n","`n"),$utf8)
        }
        Invoke-PubCommand $git @('apply','--no-index','--check','experiment.patch')
        Invoke-PubCommand $git @('apply','--no-index','experiment.patch')
        Copy-Item -LiteralPath (Join-Path $assets 'r17.rs'),(Join-Path $assets 'r17_cases.rs') -Destination 'core\src\capture\input'
        Copy-Item -LiteralPath (Join-Path $assets 'r17_focus.rs') -Destination 'core\src\platform\windows\context'
        if (!$Native) {
            $script:passed=0
            Invoke-PubCommand $cargo @('test','--locked','--target-dir',$target,'-p','screen-fix-core','--release','--lib','--features','dev-log','--','r17_publication_','--nocapture','--test-threads=1')
            if ($script:passed -ne 6) { throw "Expected 6 comparison tests, found $script:passed" }
            Invoke-PubCommand $cargo @('test','--locked','--target-dir',$target,'-p','screen-fix-core','--release','--lib','--features','dev-log','--','capture::input::control::tests::hotkey_chords','ordinary_altgr_use','r17_click_837','r17_pairing_pause_resume','pause_resolves_an_open_run','commit_of_another_field','confirmed_text_overflow','r17_joint_origin_shipping_sequence','--nocapture','--test-threads=1')
        } else {
            Invoke-PubCommand $cargo @('build','--locked','--target-dir',$target,'--release','--features','dev-log','-p','screen-fix','-p','screen-fix-input-helper')
            $app=Join-Path $target 'release\screen-fix.exe'
            if (!(Test-Path -LiteralPath (Join-Path $target 'release\screen-fix-input-helper.exe'))) { throw 'Missing standard helper' }
            foreach ($mode in $Modes) {
                $env:SCREEN_FIX_R17_PUBLICATION=$mode
                $script:metrics.Clear()
                Write-PubLine "LIVE $mode - real recording. Use only a disposable approved window and dummy data. Start, exercise keys/clicks/wheel, pause, resume, stop, then exit the recorder."
                Invoke-PubCommand $app @()
                $ipc=@($script:metrics | Where-Object { $_ -match "mode=$mode stage=ipc_" })
                $pub=@($script:metrics | Where-Object { $_ -match "mode=$mode stage=(key|mod|button|wheel)" })
                if (!$ipc.Count -or !$pub.Count) { throw "Incomplete sample for $mode. Need both standard IPC and published events." }
                foreach ($kind in 'key_down','mod_up','button_down','wheel') {
                    if (!($pub -match "stage=$kind ")) { Write-PubLine "INCOMPLETE mode=$mode missing=$kind" }
                }
            }
        }
    } finally { Pop-Location }
} catch {
    $writer.WriteLine($_.ToString())
    throw
} finally {
    $writer.Dispose()
    $env:SCREEN_FIX_R17_PUBLICATION=$prev
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}
