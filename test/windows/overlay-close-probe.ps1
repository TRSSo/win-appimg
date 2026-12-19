[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $DependImage,
    [Parameter(Mandatory)] [string] $CargoArtifacts,
    [Parameter(Mandatory)] [string] $TraceCollector,
    [Parameter(Mandatory)] [int] $Replica,
    [Parameter(Mandatory)] [string] $OverlaySource
)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This test installs a driver and creates a temporary account; run it only on a GitHub-hosted Windows runner.'
}
$TraceCollector = (Resolve-Path -LiteralPath $TraceCollector).Path
$DependImage = (Resolve-Path -LiteralPath $DependImage).Path
$work = [IO.Directory]::CreateDirectory((Join-Path $env:PUBLIC ('win-appimg-e2e-' + [guid]::NewGuid().ToString('N')))).FullName
$account = $null
$worker = $null
$collector = $null
$password = ConvertTo-SecureString ('Aa9!' + [guid]::NewGuid().ToString('N')) -AsPlainText -Force
try {
    $install = Join-Path $work 'depend'
    # Read Cargo's artifact paths instead of assuming a target/release/deps layout.
    $messages = Get-Content -LiteralPath $CargoArtifacts | ForEach-Object { ConvertFrom-Json -InputObject $_ }
    $artifacts = $messages | Where-Object reason -eq 'compiler-artifact'
    $library = @($artifacts | Where-Object { $_.target.name -eq 'win_appimg' -and 'lib' -in $_.target.kind } |
        ForEach-Object filenames | Where-Object { $_ -like '*.rlib' })
    if ($library.Count -ne 1 -or !(Test-Path -LiteralPath $library[0] -PathType Leaf)) {
        throw 'The release build did not report exactly one win_appimg Rust library.'
    }
    $search = @(
        $artifacts | ForEach-Object filenames | Where-Object { $_ -match '\.(rlib|rmeta|dll)$' } |
            ForEach-Object { 'dependency=' + (Split-Path -Parent $_) }
        $messages | Where-Object reason -eq 'build-script-executed' | ForEach-Object { $_.linked_paths }
    ) | Sort-Object -Unique
    # Match the release library's fat LTO and panic strategy so rustc reads its LLVM bitcode.
    $rustArgs = @('--edition=2024', '-C', 'panic=abort', '-C', 'lto=fat', '-C', 'opt-level=2',
        '--extern', "win_appimg=$($library[0])")
    foreach ($dir in $search) { $rustArgs += @('-L', $dir) }
    $extractor = Join-Path $work 'extract_depend.exe'
    & rustc @rustArgs -o $extractor (Join-Path $PSScriptRoot 'extract_depend.rs')
    if ($LASTEXITCODE -ne 0) { throw "Could not compile the dependency extractor: $LASTEXITCODE" }
    & $extractor $DependImage $install
    if ($LASTEXITCODE -ne 0) { throw "Could not extract the packaged dependency image: $LASTEXITCODE" }

    $packages = [IO.Directory]::CreateDirectory((Join-Path $work 'packages')).FullName
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'overlay-close-worker.ps1') -Destination $packages
    $scratch = [IO.Directory]::CreateDirectory((Join-Path $packages 'scratch')).FullName
    $account = New-LocalUser -Name ('appimg-' + [guid]::NewGuid().ToString('N').Substring(0, 8)) -Password $password
    $users = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    if ($account.SID.Value -notin (Get-LocalGroupMember -SID $users).SID.Value) {
        Add-LocalGroupMember -SID $users -Member $account
    }
    & icacls.exe $packages /grant "*$($account.SID.Value):(OI)(CI)M" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not grant access to the private test workspace.' }

    $info = [Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $info.UserName = $account.Name
    $info.Domain = $env:COMPUTERNAME
    $info.Password = $password
    $info.WorkingDirectory = $packages
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.Environment.Clear()
    foreach ($key in @('SystemRoot', 'SystemDrive', 'windir', 'ProgramFiles', 'ProgramFiles(x86)', 'COMPUTERNAME', 'OS', 'PATHEXT')) {
        $info.Environment[$key] = [Environment]::GetEnvironmentVariable($key)
    }
    $info.Environment['PATH'] = "$env:SystemRoot\System32;$env:SystemRoot"
    foreach ($key in 'TEMP', 'TMP', 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA') { $info.Environment[$key] = $scratch }
    foreach ($arg in '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File',
        (Join-Path $packages 'overlay-close-worker.ps1'), '-ExpectedSid', $account.SID.Value, '-Replica', [string]$Replica) {
        $info.ArgumentList.Add($arg)
    }
    $report = Join-Path $packages 'result.md'
    Push-Location -LiteralPath $install
    try {
        & cmd.exe /d /v:on /c install.cmd
        if ($LASTEXITCODE -ne 0) {
            if (Test-Path -LiteralPath 'install.log') { Get-Content -LiteralPath 'install.log' -Tail 60 }
            throw "Packaged install.cmd failed: $LASTEXITCODE"
        }
    } finally { Pop-Location }
    $fixture = [IO.Directory]::CreateDirectory((Join-Path $work 'image-seed\open-lookup')).FullName
    [IO.File]::WriteAllText((Join-Path $fixture 'seed.txt'), 'lower parent')
    $archive = (Resolve-Path -LiteralPath target/dwarfs.7z).Path
    $tools = Join-Path $work 'tools'
    & 7z e $archive "-o$tools" -y '-ir!mkdwarfs.exe' | Out-Null
    if ($LASTEXITCODE -ne 0 -or ![IO.File]::Exists((Join-Path $tools 'mkdwarfs.exe'))) { throw 'Missing mkdwarfs in the bundled archive.' }
    & (Join-Path $tools 'mkdwarfs.exe') -i (Split-Path -Parent $fixture) -o (Join-Path $packages 'lower.dwarfs')
    if ($LASTEXITCODE -ne 0) { throw 'Could not build the DwarFS fixture.' }

    $source = (Resolve-Path -LiteralPath $OverlaySource).Path
    $vswhere = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (!$vs) { throw 'No MSVC build tools found.' }
    $batch = Join-Path $work 'build-overlay.cmd'
    @(
        '@echo off'
        ('call "' + (Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat') + '"')
        'if errorlevel 1 exit /b %errorlevel%'
        ('pwsh.exe -NoProfile -File "' + (Join-Path $source 'scripts\build.ps1') + '" -OutputPath "' + (Join-Path $packages 'ovlfs.exe') + '" -Version v0.0.2')
        'exit /b %errorlevel%'
    ) | Set-Content -LiteralPath $batch -Encoding ascii
    & cmd.exe /d /c $batch
    if ($LASTEXITCODE -ne 0) { throw 'Could not build the exact OverlayFS revision.' }
    Copy-Item -LiteralPath (Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'WinFsp\bin\winfsp-x64.dll') -Destination $packages
    $etl = Join-Path $work 'capture.etl'
    $traceReady = Join-Path $work 'trace-ready'
    $traceStop = Join-Path $work 'trace-stop'
    $traceInfo = [Diagnostics.ProcessStartInfo]::new((Get-Command dotnet).Source)
    foreach ($arg in @($TraceCollector, 'capture', $etl, $traceReady, $traceStop)) {
        $traceInfo.ArgumentList.Add($arg)
    }
    $collector = [Diagnostics.Process]::Start($traceInfo)
    $wait = [Diagnostics.Stopwatch]::StartNew()
    while (!(Test-Path -LiteralPath $traceReady)) {
        if ($collector.HasExited -or $wait.Elapsed.TotalSeconds -gt 30) { throw 'ETW collector did not start.' }
        Start-Sleep -Milliseconds 100
    }
    $worker = [Diagnostics.Process]::Start($info)
    $stdout = $worker.StandardOutput.ReadToEndAsync()
    $stderr = $worker.StandardError.ReadToEndAsync()
    if (!$worker.WaitForExit(600000)) { throw 'The standard-user Notepad++ test timed out.' }
    foreach ($task in @($stdout, $stderr)) {
        if ($task.Wait(3000)) { Write-Host ($task.GetAwaiter().GetResult()) }
    }
    if (Test-Path -LiteralPath $report) { Get-Content -LiteralPath $report | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY }
    [IO.File]::WriteAllText($traceStop, '')
    if (!$collector.WaitForExit(60000) -or $collector.ExitCode -ne 0) { throw 'ETW collector did not stop cleanly.' }
    $windows = Join-Path $packages 'share-attempts.jsonl'
    if (Test-Path -LiteralPath $windows) {
        & dotnet $TraceCollector analyze $etl $windows
        if ($LASTEXITCODE -ne 0) { throw 'ETW trace analysis failed.' }
    }
    if ($worker.ExitCode -ne 0) { throw "The standard-user Notepad++ test failed: $($worker.ExitCode)" }
    if (!(Test-Path -LiteralPath $report)) { throw 'The standard-user worker did not write a result.' }
    $worker.Dispose()
    $worker = $null
} finally {
    if ($collector) {
        if (!$collector.HasExited) {
            [IO.File]::WriteAllText($traceStop, '')
            if (!$collector.WaitForExit(60000)) { $collector.Kill() }
        }
        $collector.Dispose()
    }
    if ($worker) {
        if (!$worker.HasExited) {
            $worker.Kill($true)
            $null = $worker.WaitForExit(10000)
        }
        $worker.Dispose()
    }
    if ($account) { Remove-LocalUser -SID $account.SID }
    $password.Dispose()
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
