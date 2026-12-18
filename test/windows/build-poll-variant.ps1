[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Work,
    [Parameter(Mandatory)] [string] $RawTools,
    [Parameter(Mandatory)] [string] $DependImage
)
$ErrorActionPreference = 'Stop'
$source = Join-Path $Work 'short-poll-source'
$target = Join-Path $Work 'short-poll-target'
& git worktree add --detach $source HEAD | Out-Host
if ($LASTEXITCODE -ne 0) { throw "Could not create isolated polling experiment worktree: $LASTEXITCODE" }
try {
    $launch = Join-Path $source 'src/win/launch.rs'
    $original = [IO.File]::ReadAllText($launch).Replace("`r`n", "`n")
    $baseline = "  for _ in 0..1000 {`n    match waiter.wait_timeout(100) {"
    $experiment = "  for _ in 0..10_000 {`n    match waiter.wait_timeout(10) {"
    if ([regex]::Matches($original, [regex]::Escape($baseline)).Count -ne 1) {
        throw 'The launcher readiness loop changed; refresh the 100 ms / 10 ms experiment.'
    }
    [IO.File]::WriteAllText($launch, $original.Replace($baseline, $experiment))
    # The experimental launcher reports only failures; successful launches incur no trace writes.
    $launcher = Join-Path $source 'src/win/launcher.rs'
    $launcherSource = [IO.File]::ReadAllText($launcher)
    $arm = '      Err(err) => self.error(&err),'
    if ([regex]::Matches($launcherSource, [regex]::Escape($arm)).Count -ne 1) {
        throw 'The launcher error arm changed; refresh the experiment diagnostics.'
    }
    $trace = @'
      Err(err) => {
        if let Some(path) = env::var_os("WIN_APPIMG_BENCH_LAUNCH_ERROR") {
          let _ = fs::write(path, format!("{err:?}"));
        }
        self.error(&err)
      }
'@
    [IO.File]::WriteAllText($launcher, $launcherSource.Replace($arm, $trace))
    & cargo build --manifest-path (Join-Path $source 'Cargo.toml') --release --locked --all-features --bin launcher --target-dir $target | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Could not build the short-poll launcher: $LASTEXITCODE" }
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
    if ($LASTEXITCODE -ne 0) { throw "Could not pack the short-poll launcher: $LASTEXITCODE" }
    if ((Get-FileHash -LiteralPath (Join-Path $target 'depend.dwarfs')).Hash -ne (Get-FileHash -LiteralPath $DependImage).Hash) {
        throw 'The short-poll launcher did not use the original dependency bundle.'
    }
    return (Join-Path $release 'win-appimg-cli.exe')
} finally {
    & git worktree remove --force $source | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Could not remove the isolated experiment worktree: $LASTEXITCODE" }
}
