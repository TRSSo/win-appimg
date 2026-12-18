[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Cli,
    [Parameter(Mandatory)] [string] $DependImage
)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This test installs a driver and creates a temporary account; run it only on a GitHub-hosted Windows runner.'
}
$Cli = (Resolve-Path -LiteralPath $Cli).Path
$DependImage = (Resolve-Path -LiteralPath $DependImage).Path
$work = [IO.Directory]::CreateDirectory((Join-Path $env:PUBLIC ('win-appimg-e2e-' + [guid]::NewGuid().ToString('N')))).FullName
$account = $null
$worker = $null
$password = ConvertTo-SecureString ('Aa9!' + [guid]::NewGuid().ToString('N')) -AsPlainText -Force
try {
    $install = Join-Path $work 'depend'
    # Use an isolated library build instead of release/LTO artifacts from the Cargo cache.
    # Only the helper uses these artifacts; the packages still use the release binaries.
    $helperTarget = Join-Path $work 'rust'
    # Resource build dependencies are intentionally unused in this library-only build.
    & cargo --config 'build.warnings="warn"' build --locked --lib --no-default-features --target-dir $helperTarget
    if ($LASTEXITCODE -ne 0) { throw "Could not build the library for the extractor: $LASTEXITCODE" }
    $build = Join-Path $helperTarget 'debug'
    $library = Join-Path $build 'libwin_appimg.rlib'
    $deps = Join-Path $build 'deps'
    if (!(Test-Path -LiteralPath $library -PathType Leaf) -or !(Test-Path -LiteralPath $deps -PathType Container)) {
        throw "The helper library or dependency directory was not produced: $library, $deps"
    }
    $extractor = Join-Path $work 'extract_depend.exe'
    & rustc --edition=2024 --extern "win_appimg=$library" -L "dependency=$deps" `
        -o $extractor (Join-Path $PSScriptRoot 'extract_depend.rs')
    if ($LASTEXITCODE -ne 0) {
        $rustcCode = $LASTEXITCODE
        # Surface the exact missing transitive crate when direct linkage fails.
        $oldLog = $env:RUSTC_LOG
        try {
            $env:RUSTC_LOG = 'rustc_metadata::locator=info'
            & rustc --edition=2024 --emit=metadata --extern "win_appimg=$library" -L "dependency=$deps" `
                -o (Join-Path $work 'extract_depend.rmeta') (Join-Path $PSScriptRoot 'extract_depend.rs')
        } finally {
            $env:RUSTC_LOG = $oldLog
        }
        throw "Could not compile the dependency extractor: $rustcCode"
    }
    & $extractor $DependImage $install
    if ($LASTEXITCODE -ne 0) { throw "Could not extract the packaged dependency image: $LASTEXITCODE" }

    # Use the bundle's original installation script, not a separate MSI/copy recipe.
    Push-Location -LiteralPath $install
    try {
        & cmd.exe /d /v:on /c install.cmd
        $installCode = $LASTEXITCODE
        if ($installCode -ne 0) {
            if (Test-Path -LiteralPath 'install.log') { Get-Content -LiteralPath 'install.log' -Tail 60 }
            throw "Packaged install.cmd failed: $installCode"
        }
    } finally {
        Pop-Location
    }

    $fixture = Join-Path $work 'fixture'
    $zip = Join-Path $work 'notepad-plus-plus.zip'
    $uri = 'https://github.com/notepad-plus-plus/notepad-plus-plus/releases/download/v8.9.9.1/npp.8.9.9.1.portable.x64.zip'
    & curl.exe --fail --location --silent --show-error --retry 2 --retry-delay 1 --max-time 90 -o $zip $uri
    if ($LASTEXITCODE -ne 0) { throw "Notepad++ download failed: $LASTEXITCODE" }
    if ((Get-FileHash -LiteralPath $zip).Hash -ne 'cbcefa34677e10fe6dd19802f7d6b3b9860cd6de62afeaae7680e09c51b47779') {
        throw 'Notepad++ fixture SHA256 mismatch.'
    }
    Expand-Archive -LiteralPath $zip -DestinationPath $fixture
    [IO.File]::WriteAllText((Join-Path $fixture 'doLocalConf.xml'), '')
    [IO.File]::WriteAllText((Join-Path $fixture 'config.xml'), '<NotepadPlus><GUIConfigs><GUIConfig name="noUpdate">yes</GUIConfig><GUIConfig name="ScintillaPrimaryView" Wrap="no"/></GUIConfigs></NotepadPlus>')
    [IO.File]::WriteAllText((Join-Path $fixture 'probe.txt'), 'original', [Text.UTF8Encoding]::new($true))

    $packages = [IO.Directory]::CreateDirectory((Join-Path $work 'packages')).FullName
    foreach ($mode in 'write', 'write-temp', 'write-memory') {
        & $Cli $fixture (Join-Path $packages "$mode.exe") "--$mode" -- 'notepad++.exe' '-multiInst' '-nosession' '{}\probe.txt'
        if ($LASTEXITCODE -ne 0) { throw "Could not build --$mode package: $LASTEXITCODE" }
    }
    # The worker receives only the finished packages, not the build/source tree.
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
    foreach ($key in @('SystemRoot', 'SystemDrive', 'windir', 'ProgramFiles', 'ProgramFiles(x86)', 'COMPUTERNAME', 'OS')) {
        $info.Environment[$key] = [Environment]::GetEnvironmentVariable($key)
    }
    $info.Environment['PATH'] = "$env:SystemRoot\System32;$env:SystemRoot"
    foreach ($key in 'TEMP', 'TMP', 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA') { $info.Environment[$key] = $scratch }
    foreach ($arg in '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File',
        (Join-Path $packages 'notepad-worker.ps1'), '-ExpectedSid', $account.SID.Value) {
        $info.ArgumentList.Add($arg)
    }
    $worker = [Diagnostics.Process]::Start($info)
    $stdout = $worker.StandardOutput.ReadToEndAsync()
    $stderr = $worker.StandardError.ReadToEndAsync()
    if (!$worker.WaitForExit(300000)) { throw 'The standard-user Notepad++ test timed out.' }
    foreach ($task in @($stdout, $stderr)) {
        if ($task.Wait(3000)) { Write-Host ($task.GetAwaiter().GetResult()) }
    }
    $report = Join-Path $packages 'result.md'
    if (Test-Path -LiteralPath $report) { Get-Content -LiteralPath $report | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY }
    if ($worker.ExitCode -ne 0) { throw "The standard-user Notepad++ test failed: $($worker.ExitCode)" }
    if (!(Test-Path -LiteralPath $report)) { throw 'The standard-user worker did not write a result.' }
} finally {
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
