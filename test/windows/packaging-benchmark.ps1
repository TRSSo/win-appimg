[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Cli,
    [Parameter(Mandatory)] [string] $DependImage,
    [Parameter(Mandatory)] [ValidatePattern('^[0-9a-fA-F]{40}$')] [string] $Baseline
)
$ErrorActionPreference = 'Stop'
$Cli = (Resolve-Path -LiteralPath $Cli).Path
$DependImage = (Resolve-Path -LiteralPath $DependImage).Path
$dependRoot = Split-Path -Parent $DependImage
$work = [IO.Directory]::CreateDirectory((Join-Path $env:RUNNER_TEMP ('packaging-' + [guid]::NewGuid().ToString('N')))).FullName
$source = Join-Path $work 'baseline'
$target = Join-Path $work 'target'
$hasWorktree = $false
$repetitions = 5

function Format-Number([double] $Value) { $Value.ToString('F1', [Globalization.CultureInfo]::InvariantCulture) }

function New-Image([int] $SizeMiB) {
    # 固定种子的随机数据避免大文件在制备镜像时缩成极小的输入。
    $inputRoot = [IO.Directory]::CreateDirectory((Join-Path $work "input-$SizeMiB")).FullName
    $data = [IO.File]::Create((Join-Path $inputRoot 'data.bin'))
    try {
        $buffer = [byte[]]::new(1MB)
        $random = [Random]::new($SizeMiB)
        for ($i = 0; $i -lt $SizeMiB; $i++) {
            $random.NextBytes($buffer)
            $data.Write($buffer, 0, $buffer.Length)
        }
    } finally {
        $data.Dispose()
    }
    $image = Join-Path $work "image-$SizeMiB.dwarfs"
    & $mkdwarfs -l 1 -i $inputRoot -o $image 2>&1 | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Could not build the DwarFS fixture: $LASTEXITCODE" }
    Remove-Item -LiteralPath $inputRoot -Recurse -Force
    if ((Get-Item -LiteralPath $image).Length -lt ($SizeMiB * 1MB * 0.9)) {
        throw "Benchmark fixture compressed unexpectedly: $image"
    }
    return $image
}

function Measure-Pack([string] $Tool, [string] $Image, [string] $Output, [bool] $WithDepend) {
    $arguments = @($Image, $Output)
    if (!$WithDepend) { $arguments += '--no-depend' }
    $arguments += @('--external', '--', 'cmd.exe', '/d', '/c', 'exit', '0')
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $lines = & $Tool @arguments
    $code = $LASTEXITCODE
    $clock.Stop()
    if ($code -ne 0) { throw "Packaging failed (exit $code): $($lines -join [Environment]::NewLine)" }
    return $clock.Elapsed.TotalMilliseconds
}

try {
    & git fetch --quiet --no-tags --depth=1 origin $Baseline
    if ($LASTEXITCODE -ne 0) { throw "Could not fetch the baseline commit $Baseline." }
    & git worktree add --detach $source $Baseline
    if ($LASTEXITCODE -ne 0) { throw 'Could not create the baseline worktree.' }
    $hasWorktree = $true
    # 只替换打包工具，两个版本均嵌入同一个已构建的启动器和依赖包。
    & cargo build --manifest-path (Join-Path $source 'Cargo.toml') --locked -r --all-features --bin cli --bin depend --target-dir $target
    if ($LASTEXITCODE -ne 0) { throw 'Could not build the baseline CLI.' }
    $release = Join-Path $target 'release'
    foreach ($name in 'launcher.exe', 'post_build.exe') {
        Copy-Item -LiteralPath (Join-Path (Split-Path -Parent $Cli) $name) -Destination $release
    }
    foreach ($name in 'winfsp.msi', 'dwarfs.7z', 'ovlfs.exe', 'depend.dwarfs') {
        Copy-Item -LiteralPath (Join-Path $dependRoot $name) -Destination $target
    }
    & (Join-Path $release 'post_build.exe')
    if ($LASTEXITCODE -ne 0) { throw 'Could not assemble the baseline CLI.' }
    if ((Get-FileHash -LiteralPath (Join-Path $target 'depend.dwarfs')).Hash -ne (Get-FileHash -LiteralPath $DependImage).Hash) {
        throw 'The two packagers did not use identical dependency images.'
    }
    $baselineCli = Join-Path $release 'win-appimg-cli.exe'
    $tools = @{ baseline = $baselineCli; candidate = $Cli }

    $imageTools = Join-Path $work 'image-tools'
    & 7z e (Join-Path $dependRoot 'dwarfs.7z') "-o$imageTools" -y '-ir!mkdwarfs.exe' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not extract the verified mkdwarfs fixture tool.' }
    $mkdwarfs = Join-Path $imageTools 'mkdwarfs.exe'
    $samples = [Collections.Generic.List[object]]::new()
    $summary = [Collections.Generic.List[string]]::new()
    $summary.Add('## Packaging prebuilt DwarFS images (Windows, warm cache)')
    $summary.Add('')
    $summary.Add("Baseline commit: $Baseline. Timings include CLI process startup and EXE assembly, not image compression or post-run hashing. Each case has a discarded warm-up and five paired runs with alternating order. Both CLIs use the same launcher, dependency image and inputs.")
    $summary.Add('')
    $summary.Add('| Image MiB | Bundle | Baseline median (ms) | Candidate median (ms) | Paired saving median (ms) | Saving range (ms) |')
    $summary.Add('| ---: | --- | ---: | ---: | ---: | ---: |')

    foreach ($size in 8, 512) {
        $image = New-Image $size
        $actual = Format-Number ((Get-Item -LiteralPath $image).Length / 1MB)
        foreach ($withDepend in $true, $false) {
            $bundle = if ($withDepend) { 'Included' } else { 'Omitted' }
            $case = [Collections.Generic.List[object]]::new()
            $expectedLength = $null
            for ($round = 0; $round -le $repetitions; $round++) {
                $order = if ($round % 2 -eq 0) { @('baseline', 'candidate') } else { @('candidate', 'baseline') }
                $rows = @{}
                $files = @{}
                foreach ($arm in $order) {
                    $out = Join-Path $work "$size-$bundle-$round-$arm.exe"
                    $files[$arm] = $out
                    $rows[$arm] = Measure-Pack $tools[$arm] $image $out $withDepend
                }
                if ($round -eq 0 -or $round -eq $repetitions) {
                    if ((Get-FileHash -LiteralPath $files.baseline).Hash -ne (Get-FileHash -LiteralPath $files.candidate).Hash) {
                        throw "Packaged EXEs differ: image $actual MiB, bundle $bundle, round $round."
                    }
                    $expectedLength = (Get-Item -LiteralPath $files.baseline).Length
                }
                foreach ($out in $files.Values) {
                    if ((Get-Item -LiteralPath $out).Length -ne $expectedLength) {
                        throw "Unexpected package length: $out"
                    }
                    Remove-Item -LiteralPath $out
                }
                if ($round -eq 0) { continue }
                $row = [pscustomobject]@{ image_mib = $actual; bundle = $bundle; round = $round
                    baseline_ms = $rows.baseline; candidate_ms = $rows.candidate
                    saving_ms = $rows.baseline - $rows.candidate }
                $case.Add($row)
                $samples.Add($row)
                Write-Host "Packaging $actual MiB $bundle, round ${round}: $(Format-Number $row.baseline_ms) -> $(Format-Number $row.candidate_ms) ms"
            }
            $middle = [int][Math]::Floor($case.Count / 2)
            $a = @($case.baseline_ms | Sort-Object)
            $b = @($case.candidate_ms | Sort-Object)
            $d = @($case.saving_ms | Sort-Object)
            $summary.Add("| $actual | $bundle | $(Format-Number $a[$middle]) | $(Format-Number $b[$middle]) | $(Format-Number $d[$middle]) | $(Format-Number $d[0]) to $(Format-Number $d[-1]) |")
        }
        Remove-Item -LiteralPath $image
    }
    $summary.Add('')
    $summary.Add('The old append path logically reads the source image twice; the new path reads it once. This is not a measurement of physical disk traffic.')
    $summary.Add('')
    $summary.Add('<details><summary>Raw paired samples</summary>')
    $summary.Add('')
    $summary.Add('~~~csv')
    foreach ($line in ($samples | ConvertTo-Csv -NoTypeInformation)) { $summary.Add($line) }
    $summary.Add('~~~')
    $summary.Add('')
    $summary.Add('</details>')
    $summary | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY
} finally {
    if ($hasWorktree) {
        & git worktree remove --force $source
        if ($LASTEXITCODE -ne 0) { throw 'Could not remove the baseline worktree.' }
    }
    Remove-Item -LiteralPath $work -Recurse -Force
}
