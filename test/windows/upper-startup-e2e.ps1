[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Cli,
    [Parameter(Mandatory)] [string] $DependImage,
    [Parameter(Mandatory)] [string] $CargoArtifacts,
    [Parameter(Mandatory)] [string] $TraceCollector,
    [Parameter(Mandatory)] [string] $OverlaySource
)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This test installs a driver and creates a temporary account; run it only on a GitHub-hosted Windows runner.'
}
$TraceCollector = (Resolve-Path -LiteralPath $TraceCollector).Path
$Cli = (Resolve-Path -LiteralPath $Cli).Path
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

    $fixture = Join-Path $work 'fixture'
    $zip = Join-Path $work 'notepad-plus-plus.zip'
    $uri = 'https://github.com/notepad-plus-plus/notepad-plus-plus/releases/download/v8.9.9.1/npp.8.9.9.1.portable.x64.zip'
    & curl.exe --fail --location --silent --show-error --connect-timeout 15 --retry 2 --retry-connrefused --max-time 90 -o $zip $uri
    if ($LASTEXITCODE -ne 0) { throw "Notepad++ download failed: $LASTEXITCODE" }
    if ((Get-FileHash -LiteralPath $zip).Hash -ne 'cbcefa34677e10fe6dd19802f7d6b3b9860cd6de62afeaae7680e09c51b47779') {
        throw 'Notepad++ fixture SHA256 mismatch.'
    }
    Expand-Archive -LiteralPath $zip -DestinationPath $fixture
    [IO.File]::WriteAllText((Join-Path $fixture 'doLocalConf.xml'), '')
    [IO.File]::WriteAllText((Join-Path $fixture 'config.xml'), '<NotepadPlus><GUIConfigs><GUIConfig name="noUpdate">yes</GUIConfig><GUIConfig name="ScintillaPrimaryView" Wrap="no"/></GUIConfigs></NotepadPlus>')
    [IO.File]::WriteAllText((Join-Path $fixture 'probe.txt'), 'original', [Text.UTF8Encoding]::new($true))

    $packages = [IO.Directory]::CreateDirectory((Join-Path $work 'packages')).FullName
    foreach ($mode in 'write-temp', 'write-memory') {
        & $Cli $fixture (Join-Path $packages "benchmark-$mode.exe") "--$mode" -- 'notepad++.exe' '-multiInst' '-nosession' '{}\probe.txt'
        if ($LASTEXITCODE -ne 0) { throw "Could not build --$mode package: $LASTEXITCODE" }
    }
    Copy-Item -LiteralPath $fixture -Destination (Join-Path $packages 'benchmark-direct') -Recurse
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'startup-benchmark.ps1') -Destination $packages
    Remove-Item -LiteralPath $fixture -Recurse -Force
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'notepad-worker.ps1'), (Join-Path $PSScriptRoot 'NotepadProbe.cs') -Destination $packages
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
        (Join-Path $packages 'notepad-worker.ps1'), '-ExpectedSid', $account.SID.Value) {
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
    & (Join-Path $PSScriptRoot 'build-overlay-open-trace.ps1') $OverlaySource (Join-Path $packages 'ovlfs.exe') $work
    # The test executable lives outside WinFsp/bin, unlike the bundled one.
    # Use the same installed DLL from the original bundle's install.cmd.
    $winfspBin = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'WinFsp\bin'
    $winfspDll = Join-Path $winfspBin 'winfsp-x64.dll'
    if (!(Test-Path -LiteralPath $winfspDll -PathType Leaf)) { throw "Installed WinFsp DLL missing: $winfspDll" }
    Copy-Item -LiteralPath $winfspDll -Destination $packages
    $info.ArgumentList.Add('-Phase')
    $info.ArgumentList.Add('benchmark')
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
    $windows = Join-Path $packages 'trace-windows.jsonl'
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
