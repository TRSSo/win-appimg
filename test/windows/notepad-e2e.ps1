[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Cli,
    [Parameter(Mandatory)] [string] $DependImage,
    [Parameter(Mandatory)] [string] $CargoArtifacts,
    [switch] $StartupBenchmark,
    [switch] $WriteTempRepeat,
    [scriptblock] $AroundRepeatWorker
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
$dwarfsPath = $null
$restoreDwarfs = $false
$oldVersion = '0.15.9'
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

    if (!$WriteTempRepeat) {
        $oldArchive = Join-Path $work 'old-dwarfs.7z'
        $oldDir = Join-Path $work 'old-dwarfs'
        $oldUri = "https://github.com/mhx/dwarfs/releases/download/v$oldVersion/dwarfs-$oldVersion-Windows-AMD64.7z"
        & curl.exe --fail --location --silent --show-error --retry 2 --retry-delay 1 --max-time 90 -o $oldArchive $oldUri
        if ($LASTEXITCODE -ne 0) { throw "Old DwarFS download failed: $LASTEXITCODE" }
        if ((Get-FileHash -LiteralPath $oldArchive).Hash -ne 'cc888ef55da9f8af5f4aa7c73243b23e8da8d8a1bd194dcc20f5d2aac6ae5ec1') {
            throw 'Old DwarFS fixture SHA256 mismatch.'
        }
        & 7z e $oldArchive "-o$oldDir" -y '-ir!dwarfs.exe' | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "Could not extract the old DwarFS: $LASTEXITCODE" }
        $oldDwarfs = Join-Path $oldDir 'dwarfs.exe'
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
    $modes = if ($WriteTempRepeat) { @('write-temp') } else { @('write', 'write-temp', 'write-memory') }
    foreach ($mode in $modes) {
        & $Cli $fixture (Join-Path $packages "$mode.exe") "--$mode" -- 'notepad++.exe' '-multiInst' '-nosession' '{}\probe.txt'
        if ($LASTEXITCODE -ne 0) { throw "Could not build --$mode package: $LASTEXITCODE" }
    }
    if ($StartupBenchmark) {
        $direct = Join-Path $packages 'benchmark-direct'
        Copy-Item -LiteralPath $fixture -Destination $direct -Recurse
        & $Cli $fixture (Join-Path $packages 'benchmark-read-only.exe') -- 'notepad++.exe' '-multiInst' '-nosession' '{}\probe.txt'
        if ($LASTEXITCODE -ne 0) { throw "Could not build read-only benchmark package: $LASTEXITCODE" }
        foreach ($mode in 'write', 'write-temp', 'write-memory') {
            Copy-Item -LiteralPath (Join-Path $packages "$mode.exe") -Destination (Join-Path $packages "benchmark-$mode.exe")
        }
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'startup-benchmark.ps1') -Destination $packages
    }
    # The acceptance worker receives the finished packages; the benchmark also needs a direct NTFS control.
    Remove-Item -LiteralPath $fixture -Recurse -Force
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'notepad-worker.ps1'), (Join-Path $PSScriptRoot 'NotepadProbe.cs') -Destination $packages
    $runtimeProbe = Join-Path $packages 'probe-runtime.exe'
    Copy-Item -LiteralPath $extractor -Destination $runtimeProbe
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
    $phases = if ($WriteTempRepeat) { @('write-temp-repeat') } else { @('fallback', 'outdated', 'mounted') }
    if ($StartupBenchmark) { $phases += 'benchmark' }
    foreach ($phase in $phases) {
        if ($phase -in 'outdated', 'write-temp-repeat') {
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
            $dwarfsPath = & $extractor --runtime-path
            if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $dwarfsPath -PathType Leaf)) {
                throw 'Could not identify the DwarFS installed by the original install.cmd.'
            }
            $bundledDwarfs = Join-Path $install 'dwarfs.exe'
            if ((Get-FileHash -LiteralPath $dwarfsPath).Hash -ne (Get-FileHash -LiteralPath $bundledDwarfs).Hash) {
                throw 'Installed DwarFS does not match the packaged binary.'
            }
            if ($phase -eq 'outdated') {
                # Only alter the DwarFS binary installed by this test on the hosted runner.
                $restoreDwarfs = $true
                Copy-Item -LiteralPath $oldDwarfs -Destination $dwarfsPath -Force
                $oldHelp = & $dwarfsPath -h 2>&1
                if ($LASTEXITCODE -ne 0 -or !($oldHelp | Select-String -SimpleMatch "dwarfs (v$oldVersion")) {
                    throw "Installed fixture did not report DwarFS $oldVersion (exit ${LASTEXITCODE}): $($oldHelp | Out-String)"
                }
                Write-Host ($oldHelp | Select-String -SimpleMatch "dwarfs (v$oldVersion" | Select-Object -First 1)
            }
        } elseif ($phase -eq 'mounted') {
            Copy-Item -LiteralPath $bundledDwarfs -Destination $dwarfsPath -Force
            $restoreDwarfs = $false
        }
        if ($phase -eq 'write-temp-repeat') {
            $bin = Split-Path -Parent $dwarfsPath
            $sdk = Split-Path -Parent $bin
            $source = Join-Path $sdk 'samples\passthrough\passthrough.c'
            if (!(Test-Path -LiteralPath $source) -or !(Test-Path -LiteralPath (Join-Path $sdk 'lib\winfsp-x64.lib'))) {
                $msi = @(Get-ChildItem -LiteralPath $install -Filter '*.msi' -File -Recurse)
                if ($msi.Count -ne 1) { throw "Expected one bundled WinFsp installer, found $($msi.Count)." }
                $stage = Join-Path $work 'winfsp-sdk'
                $extractMsi = Start-Process msiexec.exe -ArgumentList ('/a "{0}" /qn TARGETDIR="{1}"' -f $msi[0].FullName, $stage) -Wait -PassThru
                if ($extractMsi.ExitCode -ne 0) { throw "WinFsp administrative extraction failed: $($extractMsi.ExitCode)" }
                $samples = @(Get-ChildItem -LiteralPath $stage -Filter passthrough.c -File -Recurse |
                    Where-Object { $_.Directory.Name -eq 'passthrough' })
                if ($samples.Count -ne 1) { throw 'WinFsp SDK did not supply a unique passthrough source.' }
                $source = $samples[0].FullName
                $sdk = $samples[0].Directory.Parent.Parent.FullName
            }
            $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
            $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
            if (!$vs) { throw 'MSVC is required for the bundled WinFsp passthrough control.' }
            $vc = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
            # Replay the documented early request window without changing the installed driver.
            $stock = [IO.File]::ReadAllText($source).Replace([string][char]13, '')
            $mountCall = '    Result = FspFileSystemSetMountPoint(Ptfs->FileSystem, MountPoint);'
            $startCall = '    Result = FspFileSystemStartDispatcher(Ptfs->FileSystem, 0);'
            if ([regex]::Matches($stock, [regex]::Escape($mountCall)).Count -ne 1 -or
                [regex]::Matches($stock, [regex]::Escape($startCall)).Count -ne 1) {
                throw 'Bundled WinFsp sample differs from the expected mount/dispatcher code.'
            }
            $mountProbe = @'
static volatile LONG TDispatcherReady = 0;

static DWORD WINAPI TProbeMountedExe(LPVOID Context)
{
    PWSTR root = Context;
    WCHAR path[32768];
    if (FAILED(StringCchPrintfW(path, ARRAYSIZE(path), L"%s\\notepad++.exe", root)))
        return 1;
    const LONG at_open = InterlockedCompareExchange(&TDispatcherReady, 0, 0);
    const ULONGLONG began = GetTickCount64();
    const HANDLE file = CreateFileW(path, FILE_EXECUTE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        0, OPEN_EXISTING, 0, 0);
    const DWORD status = INVALID_HANDLE_VALUE == file ? GetLastError() : ERROR_SUCCESS;
    const ULONGLONG elapsed = GetTickCount64() - began;
    const LONG at_return = InterlockedCompareExchange(&TDispatcherReady, 0, 0);
    if (INVALID_HANDLE_VALUE != file)
        CloseHandle(file);
    WCHAR out[32768];
    DWORD len = GetEnvironmentVariableW(L"WIN_APPIMG_TEST_ORDER_LOG", out, ARRAYSIZE(out));
    if (len > 0 && len < ARRAYSIZE(out))
    {
        HANDLE log = CreateFileW(out, GENERIC_WRITE, FILE_SHARE_READ, 0, CREATE_ALWAYS, 0, 0);
        if (INVALID_HANDLE_VALUE != log)
        {
            char buf[160];
            DWORD written;
            if (SUCCEEDED(StringCchPrintfA(buf, ARRAYSIZE(buf),
                "open_win32=%lu ready_at_open=%ld ready_at_return=%ld elapsed_ms=%llu\r\n",
                status, at_open, at_return, (unsigned long long)elapsed)))
                WriteFile(log, buf, (DWORD)lstrlenA(buf), &written, 0);
            CloseHandle(log);
        }
    }
    return 0;
}
'@
            $startFirst = @'
    if (GetEnvironmentVariableW(L"WIN_APPIMG_TEST_DISPATCH_FIRST", 0, 0))
    {
        Result = FspFileSystemStartDispatcher(Ptfs->FileSystem, 0);
        if (!NT_SUCCESS(Result))
            goto exit;
    }

'@
            $startAfter = @'
    const BOOL dispatch_first = 0 != GetEnvironmentVariableW(L"WIN_APPIMG_TEST_DISPATCH_FIRST", 0, 0);
    InterlockedExchange(&TDispatcherReady, dispatch_first);
    HANDLE probe = CreateThread(0, 0, TProbeMountedExe, FspFileSystemMountPoint(Ptfs->FileSystem), 0, 0);
    Sleep(300);
    Result = dispatch_first ? STATUS_SUCCESS : FspFileSystemStartDispatcher(Ptfs->FileSystem, 0);
    if (NT_SUCCESS(Result))
        InterlockedExchange(&TDispatcherReady, 1);
    if (0 != probe)
    {
        if (NT_SUCCESS(Result))
            WaitForSingleObject(probe, 2000);
        CloseHandle(probe);
    }
'@
            $entry = 'static NTSTATUS SvcStart('
            if (!$stock.Contains($entry)) { throw 'Expected service entry was not found.' }
            $patched = $stock.Replace($entry, $mountProbe + [char]10 + $entry).Replace($startCall, $startAfter).Replace($mountCall, $startFirst + [char]10 + $mountCall)
            $source = Join-Path $work 'passthrough-order.c'
            [IO.File]::WriteAllText($source, $patched, [Text.UTF8Encoding]::new($false))
            $sample = Join-Path $packages 'passthrough.exe'
            $buildCmd = Join-Path $work 'build-passthrough.cmd'
            @(
                '@echo off',
                ('call "{0}" >nul || exit /b 1' -f $vc),
                ('cl.exe /nologo /O2 /W3 /DUNICODE /D_UNICODE /I"{0}" /Fo"{1}" "{2}" /link /LIBPATH:"{3}" winfsp-x64.lib advapi32.lib /OUT:"{4}"' -f
                    (Join-Path $sdk 'inc'), (Join-Path $work 'passthrough.obj'), $source, (Join-Path $sdk 'lib'), $sample)
            ) | Set-Content -LiteralPath $buildCmd -Encoding ascii
            & cmd.exe /d /c $buildCmd
            if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $sample -PathType Leaf)) { throw 'Build of the bundled WinFsp passthrough sample failed.' }
            Copy-Item -LiteralPath (Join-Path $bin 'winfsp-x64.dll') -Destination $packages
            $info.Environment['WIN_APPIMG_TEST_PASSTHROUGH_BIN'] = $sample
        }
        $info.ArgumentList.Add('-Phase')
        $info.ArgumentList.Add($phase)
        if ($phase -eq 'outdated') {
            $info.ArgumentList.Add('-OldVersion')
            $info.ArgumentList.Add($oldVersion)
        }
        if ($phase -eq 'write-temp-repeat' -and $AroundRepeatWorker) {
            $info.Environment['WIN_APPIMG_TEST_TRACE_WINDOW'] = '1'
            & $AroundRepeatWorker 'start'
        }
        $worker = [Diagnostics.Process]::Start($info)
        $stdout = $worker.StandardOutput.ReadToEndAsync()
        $stderr = $worker.StandardError.ReadToEndAsync()
        $timeoutMs = if ($WriteTempRepeat) { 3050000 } else { 300000 }
        if (!$worker.WaitForExit($timeoutMs)) { throw 'The standard-user Notepad++ test timed out.' }
        foreach ($task in @($stdout, $stderr)) {
            if ($task.Wait(3000)) { Write-Host ($task.GetAwaiter().GetResult()) }
        }
        if ($phase -eq 'write-temp-repeat' -and $AroundRepeatWorker) { & $AroundRepeatWorker 'stop' }
        if (Test-Path -LiteralPath $report) { Get-Content -LiteralPath $report | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY }
        if ($worker.ExitCode -ne 0) { throw "The standard-user Notepad++ test failed: $($worker.ExitCode)" }
        if (!(Test-Path -LiteralPath $report)) { throw 'The standard-user worker did not write a result.' }
        $worker.Dispose()
        $worker = $null
        if ($phase -eq 'outdated') {
            $info.ArgumentList.RemoveAt($info.ArgumentList.Count - 1)
            $info.ArgumentList.RemoveAt($info.ArgumentList.Count - 1)
        }
        $info.ArgumentList.RemoveAt($info.ArgumentList.Count - 1)
        $info.ArgumentList.RemoveAt($info.ArgumentList.Count - 1)
        Remove-Item -LiteralPath $report
        Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value ''
    }
} finally {
    if ($worker) {
        if (!$worker.HasExited) {
            $worker.Kill($true)
            $null = $worker.WaitForExit(10000)
        }
        $worker.Dispose()
    }
    if ($restoreDwarfs) { Copy-Item -LiteralPath $bundledDwarfs -Destination $dwarfsPath -Force }
    if ($account) { Remove-LocalUser -SID $account.SID }
    $password.Dispose()
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
