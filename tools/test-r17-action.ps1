[CmdletBinding()]
param([string]$Log='action-tests.log')
$ErrorActionPreference='Stop'
$root=Split-Path -Parent $PSScriptRoot
$assets=Join-Path $PSScriptRoot 'r17-action'
$target=Join-Path $root 'target\r17-action'
$work=Join-Path ([System.IO.Path]::GetTempPath()) ('sfpub-'+[guid]::NewGuid().ToString('N'))
$path=$ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Log)
$utf8=[Text.UTF8Encoding]::new($false)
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
    [void][IO.Directory]::CreateDirectory($work)
    foreach ($item in 'core','ui','protocol','deploy','Cargo.toml','Cargo.lock') {
        Copy-Item -LiteralPath (Join-Path $root $item) -Destination $work -Recurse
    }
    Push-Location $work
    try {
        $patch=[IO.File]::ReadAllText((Join-Path $assets 'experiment.patch')).Replace("`r`n","`n")
        [IO.File]::WriteAllText((Join-Path $work 'experiment.patch'),$patch,$utf8)
        foreach ($m in [regex]::Matches($patch,'(?m)^--- a/(core/src/[a-z0-9_/.]+\.rs)$')) {
            $file=Join-Path $work $m.Groups[1].Value
            [IO.File]::WriteAllText($file,[IO.File]::ReadAllText($file).Replace("`r`n","`n"),$utf8)
        }
        Invoke-PubCommand $git @('apply','--no-index','--check','experiment.patch')
        Invoke-PubCommand $git @('apply','--no-index','experiment.patch')
        Copy-Item -LiteralPath (Join-Path $assets 'action_cases.rs') -Destination 'core\src\platform\windows\input'
            $script:passed=0
            Invoke-PubCommand $cargo @('test','--locked','--target-dir',$target,'-p','screen-fix-core','--release','--lib','--features','dev-log','--','r17_action_','--nocapture','--test-threads=1')
            if ($script:passed -ne 6) { throw "Expected 6 comparison tests, found $script:passed" }
            Invoke-PubCommand $cargo @('test','--locked','--target-dir',$target,'-p','screen-fix-core','--release','--lib','--features','dev-log','--','capture::input::control::tests::hotkey_chords','ordinary_altgr_use','r17_click_837','r17_pairing_pause_resume','pause_resolves_an_open_run','commit_of_another_field','confirmed_text_overflow','r17_joint_origin_shipping_sequence','--nocapture','--test-threads=1')
    } finally { Pop-Location }
} catch {
    $writer.WriteLine($_.ToString())
    throw
} finally {
    $writer.Dispose()
    if (Test-Path -LiteralPath $work) { Remove-Item -LiteralPath $work -Recurse -Force }
}
