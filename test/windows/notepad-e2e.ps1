[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Cli,
    [Parameter(Mandatory)] [string] $RuntimeAssets
)
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This test installs a driver and creates a temporary account; run it only on a GitHub-hosted Windows runner.'
}
$Cli = (Resolve-Path -LiteralPath $Cli).Path
$assets = (Resolve-Path -LiteralPath $RuntimeAssets).Path
$work = [IO.Directory]::CreateDirectory((Join-Path $env:PUBLIC ('win-appimg-e2e-' + [guid]::NewGuid().ToString('N')))).FullName
$account = $null
$worker = $null
$password = ConvertTo-SecureString ('Aa9!' + [guid]::NewGuid().ToString('N')) -AsPlainText -Force
try {
    $msi = Join-Path $assets 'winfsp.msi'
    $installLog = Join-Path $work 'winfsp-install.log'
    $installer = Start-Process msiexec.exe -Wait -PassThru -ArgumentList @(
        '/i', ('"{0}"' -f $msi), '/qn', '/norestart', 'ADDLOCAL=F.Developer',
        '/l*v', ('"{0}"' -f $installLog)
    )
    if ($installer.ExitCode -ne 0) {
        Get-Content -LiteralPath $installLog -Tail 60
        throw "WinFsp installation failed: $($installer.ExitCode)"
    }
    $bin = @(
        (Join-Path ${env:ProgramFiles(x86)} 'WinFsp/bin')
        (Join-Path $env:ProgramFiles 'WinFsp/bin')
    ) | Where-Object { Test-Path -LiteralPath (Join-Path $_ 'winfsp-x64.dll') } | Select-Object -First 1
    if (!$bin -or !(Test-Path -LiteralPath (Join-Path $bin 'memfs-x64.exe'))) {
        throw 'WinFsp DLL or MemFS fixture was not installed.'
    }
    $dwarfs = [IO.Directory]::CreateDirectory((Join-Path $work 'dwarfs')).FullName
    & 7z e (Join-Path $assets 'dwarfs.7z') "-o$dwarfs" -y | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "DwarFS archive extraction failed: $LASTEXITCODE" }
    Copy-Item -LiteralPath (Join-Path $dwarfs 'dwarfs.exe'), (Join-Path $assets 'ovlfs.exe') -Destination $bin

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
