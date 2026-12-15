[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$release = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../target/release'))
$target = Split-Path -Parent $release
$root = Join-Path $env:RUNNER_TEMP ('win-appimg-memory-' + [guid]::NewGuid().ToString('N'))
$null = [IO.Directory]::CreateDirectory($root)
$installerLog = Join-Path $root 'winfsp-install.log'

try {
    # post_build has already downloaded and checksum-verified these dependencies.
    $msi = Join-Path $target 'winfsp.msi'
    $installer = Start-Process -FilePath msiexec.exe -ArgumentList @(
        '/qn', '/norestart', '/i', ('"{0}"' -f $msi),
        'ADDLOCAL=F.Developer', '/l*v', ('"{0}"' -f $installerLog)
    ) -Wait -PassThru
    if ($installer.ExitCode -ne 0) {
        Get-Content -LiteralPath $installerLog -Tail 100 -ErrorAction SilentlyContinue
        throw "WinFsp install failed: $($installer.ExitCode)"
    }

    $bin = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'WinFsp/bin'
    $archive = Join-Path $target 'dwarfs.7z'
    # The upstream archive places dwarfs.exe below a versioned directory.
    & 7z e $archive "-o$root" -y
    if ($LASTEXITCODE -ne 0) { throw "Could not extract DwarFS: $LASTEXITCODE" }
    Copy-Item -LiteralPath (Join-Path $root 'dwarfs.exe'), (Join-Path $target 'ovlfs.exe') -Destination $bin
    if (!(Test-Path -LiteralPath (Join-Path $bin 'memfs-x64.exe'))) { throw 'WinFsp MemFS was not installed' }

    $fixture = Join-Path $root 'fixture'
    $null = [IO.Directory]::CreateDirectory($fixture)
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'windows-memory-payload.ps1') -Destination (Join-Path $fixture 'probe.ps1')
    [IO.File]::WriteAllText((Join-Path $fixture 'seed.txt'), 'packaged seed')
    $report = Join-Path $root 'result.txt'
    $image = Join-Path $root 'memory-probe.exe'
    $cli = Join-Path $release 'win-appimg-cli.exe'
    $shell = (Get-Command pwsh -CommandType Application).Source
    & $cli $fixture $image -c 1 --write-memory --external --no-depend -- $shell -NoLogo -NoProfile -NonInteractive -File '{}\probe.ps1' $report
    if ($LASTEXITCODE -ne 0) { throw "Packaging failed: $LASTEXITCODE" }

    $process = Start-Process -FilePath $image -PassThru
    try {
        if (!$process.WaitForExit(90000)) {
            $process.Kill($true)
            throw 'Packaged Memory-mode app did not exit in time'
        }
        $code = $process.ExitCode
    } finally {
        $process.Dispose()
    }
    if (!(Test-Path -LiteralPath $report)) { throw "No packaged payload report; exit code $code" }
    $lines = @(Get-Content -LiteralPath $report)
    $lines | Write-Host
    if ($code -ne 0 -or 'PASS packaged Memory mode' -notin $lines) {
        throw "Packaged Memory-mode smoke test failed: $code"
    }
    if ((Test-Path -LiteralPath (Join-Path $fixture 'generated')) -or
        (Test-Path -LiteralPath (Join-Path $root 'memory-probe.data'))) {
        throw 'Memory mode wrote to the source fixture or created a persistent upper layer'
    }
    $mounted = $lines | Where-Object { $_ -like 'mount=*' }
    if (!$mounted) { throw 'Packaged payload did not report its mount path' }
    $mountPath = $mounted.Substring(6)
    $deadline = (Get-Date).AddSeconds(10)
    while (Test-Path -LiteralPath $mountPath) {
        if ((Get-Date) -ge $deadline) { throw 'Packaged Memory-mode overlay was not cleaned up' }
        Start-Sleep -Milliseconds 100
    }
} finally {
    Remove-Item -LiteralPath $root -Force -Recurse -ErrorAction SilentlyContinue
}
