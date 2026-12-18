[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Work,
    [Parameter(Mandatory)] [string] $RawTools,
    [Parameter(Mandatory)] [string] $DependImage
)
$ErrorActionPreference = 'Stop'
$source = Join-Path $Work 'baseline-poll-source'
$target = Join-Path $Work 'baseline-poll-target'
& git worktree add --detach $source HEAD | Out-Host
if ($LASTEXITCODE -ne 0) { throw "Could not create isolated polling experiment worktree: $LASTEXITCODE" }
try {
    $launch = Join-Path $source 'src/win/launch.rs'
    $original = [IO.File]::ReadAllText($launch)
    $current = 'const DEPEND_POLL_MS: u32 = 10;'
    $baseline = 'const DEPEND_POLL_MS: u32 = 100;'
    if ([regex]::Matches($original, [regex]::Escape($current)).Count -ne 1) {
        throw 'The polling interval changed; refresh the 100 ms / 10 ms comparison.'
    }
    [IO.File]::WriteAllText($launch, $original.Replace($current, $baseline))
    & cargo build --manifest-path (Join-Path $source 'Cargo.toml') --release --locked --all-features --bin launcher --target-dir $target | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Could not build the 100 ms baseline launcher: $LASTEXITCODE" }
    $release = Join-Path $target 'release'
    foreach ($file in 'cli.exe', 'depend.exe', 'post_build.exe') {
        Copy-Item -LiteralPath (Join-Path $RawTools $file) -Destination $release
    }
    $dependDir = Split-Path -Parent $DependImage
    $baselineLauncher = Join-Path $dependDir 'release/launcher.exe'
    if ((Get-FileHash -LiteralPath (Join-Path $release 'launcher.exe')).Hash -eq (Get-FileHash -LiteralPath $baselineLauncher).Hash) {
        throw 'The two launcher binaries unexpectedly match.'
    }
    foreach ($file in 'winfsp.msi', 'dwarfs.7z', 'ovlfs.exe', 'depend.dwarfs') {
        Copy-Item -LiteralPath (Join-Path $dependDir $file) -Destination $target
    }
    & (Join-Path $release 'post_build.exe') | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Could not pack the 100 ms baseline launcher: $LASTEXITCODE" }
    if ((Get-FileHash -LiteralPath (Join-Path $target 'depend.dwarfs')).Hash -ne (Get-FileHash -LiteralPath $DependImage).Hash) {
        throw 'The 100 ms baseline launcher did not use the original dependency bundle.'
    }
    return (Join-Path $release 'win-appimg-cli.exe')
} finally {
    & git worktree remove --force $source | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Could not remove the isolated experiment worktree: $LASTEXITCODE" }
}
