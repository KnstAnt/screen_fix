# Windows PowerShell 5.1 or PowerShell 7. Both builds use the locked workspace.
[CmdletBinding()]
param([switch]$HashOnly)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = Join-Path $root 'target'
$out = Join-Path $target ('png-hash-' + [guid]::NewGuid().ToString('N'))
$copy = Join-Path $out 'src'
$null = New-Item -ItemType Directory -Path $copy -Force
Write-Host "Logs: $out"

function Build-HashFixture([string]$Mode) {
    $lib = $null
    $exe = $null
    $cfg = @()
    $messages = & cargo test --locked --release --lib -p screen-fix-core --features dev-log --no-run --message-format=json-render-diagnostics --target-dir $target
    if ($LASTEXITCODE -ne 0) { throw "$Mode build failed" }
    foreach ($line in $messages) {
        if ($line -notmatch 'blake3|screen_fix_core') { continue }
        $msg = $line | ConvertFrom-Json
        if ($msg.reason -eq 'compiler-artifact') {
            if ($msg.target.name -eq 'blake3') { $lib = $msg }
            if ($msg.target.name -eq 'screen_fix_core' -and $msg.profile.test -and $msg.executable) { $exe = $msg.executable }
        }
        if ($msg.reason -eq 'build-script-executed' -and $msg.package_id -match '#blake3@') {
            $cfg = @($msg.cfgs | Where-Object { $_ -like 'blake3_*' })
        }
    }
    if (!$exe -or !$lib -or (($lib.features -contains 'pure') -ne ($Mode -eq 'pure'))) {
        throw "$Mode missing test executable or unexpected BLAKE3 features"
    }
    "BUILD $Mode $($lib.package_id) features=$($lib.features -join ',') cfg=$($cfg -join ',')" |
        Tee-Object -FilePath (Join-Path $out "$Mode-build.txt") | Out-Host
    return $exe
}

function Invoke-HashFixture([string]$Exe, [string]$Label, [string]$Name) {
    $stdout = Join-Path $out "$Label.log"
    $stderr = Join-Path $out "$Label.stderr.log"
    $proc = Start-Process -FilePath $Exe -WorkingDirectory (Join-Path $root 'core') -NoNewWindow -Wait -PassThru `
        -ArgumentList @($Name,'--exact','--ignored','--nocapture','--test-threads=1') `
        -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    $lines = @(Get-Content -LiteralPath $stdout)
    if ($proc.ExitCode -ne 0 -or !($lines -match 'test result: ok\. 1 passed; 0 failed;')) {
        Get-Content -LiteralPath $stderr -Tail 10 | Out-Host
        throw "$Label failed or did not run exactly one test. See $stdout and $stderr"
    }
    return $lines
}

# Change only the disposable source copy. Both dependency edges must agree.
Push-Location -LiteralPath $copy
try {
    foreach ($item in 'Cargo.toml','Cargo.lock','core','protocol','ui','deploy') {
        Copy-Item -LiteralPath (Join-Path $root $item) -Destination $copy -Recurse
    }
    # Build the unmodified production dependency graph before enabling the reference mode.
    $standard = Build-HashFixture 'standard'
    foreach ($relative in 'core/Cargo.toml','core/capture/native-observation/Cargo.toml') {
        $path = Join-Path $copy $relative
        $old = [IO.File]::ReadAllText($path)
        $new = $old.Replace('blake3 = "1"', 'blake3 = { version = "1", features = ["pure"] }')
        if ($old -ceq $new) { throw "Expected standard BLAKE3 dependency missing in $relative" }
        [IO.File]::WriteAllText($path, $new, [Text.UTF8Encoding]::new($false))
    }
    $pure = Build-HashFixture 'pure'
    if ($pure -eq $standard) { throw 'Expected distinct Cargo test artifacts' }
} finally {
    Pop-Location
    Remove-Item -LiteralPath $copy -Recurse -Force
}

$hashTest = 'platform::windows::still_png::hash_tests::r17_png_hash_comparison'
$jointTest = 'platform::windows::monitor::integration_tests::joint::joint_capture_registration_4k_stress'
$bins = @{ pure=$pure; standard=$standard }
$refVectors = $null
$rows = @()
$index = 0
foreach ($mode in 'pure','standard','standard','pure') {
    $index++
    $lines = @(Invoke-HashFixture $bins[$mode] "$mode-$index" $hashTest)
    # libtest may prepend the test name to the first record.
    $vectors = @($lines | ForEach-Object {
        if ($_ -cmatch 'PERF_HASH_VECTOR (\d+ \d+ \d+ \d+ [0-9a-f]{64})$') { $Matches[1] }
    })
    if ($vectors.Count -ne 48) { throw "$mode missing hash vectors" }
    if ($null -eq $refVectors) { $refVectors = $vectors }
    for ($i = 0; $i -lt 48; $i++) {
        if ($vectors[$i] -cne $refVectors[$i]) { throw "$mode digest mismatch at vector $i" }
    }
    foreach ($width in 1920,3840) {
        $record = @($lines -match "^PERF_HASH_US,$width,")
        if ($record.Count -ne 1) { throw "$mode missing $width metrics" }
        $v = $record[0] -split ','
        if ($v.Count -ne 9 -or $v[4] -ne '96') { throw 'Incomplete hash measurement' }
        $rows += [pscustomobject]@{ Run=$index; Mode=$mode; Width=$width; N=$v[4]; P50_us=$v[6]; P95_us=$v[7]; Max_us=$v[8] }
    }
}
Write-Output 'MATCH 48/48 full BLAKE3 digests in all four runs'
$rows | Format-Table -AutoSize | Out-String | Write-Output
if (!$HashOnly) {
    foreach ($mode in 'pure','standard') {
        $lines = @(Invoke-HashFixture $bins[$mode] "$mode-joint" $jointTest)
        $hash = @($lines -match '^PERF_CSV,joint_png,150,0,png_hash,')
        if ($hash.Count -ne 1) { throw "$mode missing joint hash metrics" }
        Write-Output "JOINT $mode (n,total_us,p50_us,p95_us,max_us)"
        $hash
        $lines -match '^PERF_JOINT_(CODEC|INPUT|RESULT) '
    }
}
