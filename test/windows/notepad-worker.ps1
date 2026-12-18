[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $ExpectedSid,
    [Parameter(Mandatory)] [ValidateSet('fallback', 'outdated', 'mounted', 'benchmark', 'write-temp-repeat')] [string] $Phase,
    [string] $OldVersion
)
$ErrorActionPreference = 'Stop'
$rows = [Collections.Generic.List[string]]::new()
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if ($identity.User.Value -ne $ExpectedSid -or $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Worker is not running under the expected standard account.'
}
Add-Type -Path (Join-Path $PSScriptRoot 'NotepadProbe.cs')
if ($Phase -eq 'benchmark') {
    & (Join-Path $PSScriptRoot 'startup-benchmark.ps1')
    return
}
if ($Phase -eq 'outdated') {
    $probe = Join-Path $PSScriptRoot 'probe-runtime.exe'
    $probeOutput = & $probe --check-outdated $OldVersion 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw "Old runtime probe failed (exit $LASTEXITCODE, expected DwarFS $OldVersion): $probeOutput"
    }
    Write-Host $probeOutput
}

function Assert-Document([string] $File, [string] $Expected) {
    $utf8 = [Text.UTF8Encoding]::new($true)
    $expectedBytes = [byte[]]($utf8.GetPreamble() + $utf8.GetBytes($Expected))
    if ([Convert]::ToHexString([IO.File]::ReadAllBytes($File)) -cne [Convert]::ToHexString($expectedBytes)) {
        throw "Unexpected document bytes: $File"
    }
}

function Invoke-Editor([string] $Package, [string] $Mode, [string] $Initial, [int] $Wrap, [switch] $Save) {
    $launcher = Start-Process -FilePath $Package -PassThru
    $null = $launcher.Handle
    $app = $null
    $declinedInstall = $false
    $acceptedCompat = $false
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(40)
        $children = @()
        $editor = [IntPtr]::Zero
        do {
            if ($launcher.HasExited) { throw "Launcher exited during startup: $($launcher.ExitCode)" }
            if ($Mode -eq 'fallback' -and !$acceptedCompat) {
                if (!$declinedInstall) {
                    $declinedInstall = [NotepadProbe]::TryChooseDialog($launcher.Id, 'Install dependency', '依赖安装提示', 2)
                } else {
                    $acceptedCompat = [NotepadProbe]::TryChooseDialog($launcher.Id, 'Compatibility mode', '兼容模式提示', 1)
                }
            }
            $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($launcher.Id)")
            $appInfo = $children | Where-Object Name -eq 'notepad++.exe' | Select-Object -First 1
            if ($appInfo -and !$app) {
                $app = [Diagnostics.Process]::GetProcessById($appInfo.ProcessId)
                # Hold the process object open so the exit code survives File > Exit.
                $null = $app.Handle
            }
            if ($app) {
                $app.Refresh()
                if ($app.HasExited) { throw 'Notepad++ exited during startup.' }
                $main = $app.MainWindowHandle
                if ($main -ne [IntPtr]::Zero -and $app.MainWindowTitle -like '*probe.txt*') {
                    $editor = [NotepadProbe]::FindEditor($main, $Initial.Length)
                    if ($editor -ne [IntPtr]::Zero) { break }
                }
            }
            Start-Sleep -Milliseconds 150
        } while ([DateTime]::UtcNow -lt $deadline)
        if ($editor -eq [IntPtr]::Zero) {
            $names = $children.Name -join ', '
            $dialog = [NotepadProbe]::WindowDetails($launcher.Id)
            $exit = 'not available'
            # 只关闭已确认的失败弹窗，不重试，也不把失败算作通过。
            if ([NotepadProbe]::TryChooseDialog($launcher.Id, 'Launch error', '启动错误提示', 8) -and
                $launcher.WaitForExit(2000)) {
                $exit = $launcher.get_ExitCode()
            }
            throw "Notepad++ did not open probe.txt (install declined: $declinedInstall; compatibility accepted: $acceptedCompat). Launcher children: $names. Launcher dialog: $dialog. Exit code: $exit."
        }
        if ($Mode -eq 'fallback') {
            if (!$declinedInstall -or !$acceptedCompat -or
                ($children.Name | Where-Object { $_ -in 'dwarfs.exe', 'ovlfs.exe', 'memfs-x64.exe' })) {
                throw 'Expected real compatibility dialogs and no mount helper processes.'
            }
            $mount = Split-Path -Parent $appInfo.ExecutablePath
            $sessionDir = Split-Path -Parent $mount
            $document = Join-Path $mount 'probe.txt'
            if ((Split-Path -Parent $sessionDir) -ine $env:TEMP -or
                ([IO.File]::GetAttributes($mount) -band [IO.FileAttributes]::ReparsePoint) -or
                !$appInfo.CommandLine.Contains($document, [StringComparison]::OrdinalIgnoreCase)) {
                throw 'Compatibility mode did not run the document from a plain temporary directory.'
            }
        } elseif ($env:WIN_APPIMG_TEST_DIRECT_NTFS) {
            if ($declinedInstall -or $acceptedCompat -or
                ($children.Name | Where-Object { $_ -in 'dwarfs.exe', 'ovlfs.exe', 'memfs-x64.exe' })) {
                throw 'Direct NTFS control unexpectedly used a mount helper or compatibility dialog.'
            }
            $mount = Split-Path -Parent $appInfo.ExecutablePath
            $sessionDir = Split-Path -Parent $mount
            $document = Join-Path $mount 'probe.txt'
            if ((Split-Path -Parent $sessionDir) -ine $env:TEMP -or
                ([IO.File]::GetAttributes($mount) -band [IO.FileAttributes]::ReparsePoint) -or
                !$appInfo.CommandLine.Contains($document, [StringComparison]::OrdinalIgnoreCase)) {
                throw 'Direct NTFS control did not run the document from a plain temporary directory.'
            }
        } else {
            $overlay = $children | Where-Object Name -eq 'ovlfs.exe' | Select-Object -First 1
            $memfs = $children | Where-Object Name -eq 'memfs-x64.exe' | Select-Object -First 1
            $expectedDwarfs = !$env:WIN_APPIMG_TEST_NTFS_LOWER
            $hasDwarfs = 'dwarfs.exe' -in $children.Name
            if (!$overlay -or $hasDwarfs -ne $expectedDwarfs -or [bool]$memfs -ne ($Mode -eq 'write-memory')) {
                throw 'Expected DwarFS/OverlayFS/MemFS process topology not found; extraction does not count.'
            }
            if ($overlay.CommandLine -notmatch '(?:^|\s)-m\s+([A-Za-z0-9_-]+)(?:\s|$)') {
                throw 'Could not identify OverlayFS mount point from its command line.'
            }
            $mountName = $Matches[1]
            $roots = @(Get-ChildItem -LiteralPath $env:TEMP -Directory -Force | ForEach-Object {
                $mount = Join-Path $_.FullName $mountName
                if ([IO.File]::Exists((Join-Path $mount 'probe.txt'))) { $mount }
            })
            if ($roots.Count -ne 1) { throw "Expected exactly one test mount, found $($roots.Count)." }
            $mount = $roots[0]
            $sessionDir = Split-Path -Parent $mount
            $document = Join-Path $mount 'probe.txt'
            if (!([IO.File]::GetAttributes($mount) -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'The app root is not a mounted directory.'
            }
            if (!$appInfo.CommandLine.Contains($document, [StringComparison]::OrdinalIgnoreCase)) {
                throw 'Notepad++ was not launched with the document on OverlayFS.'
            }
        }
        Assert-Document $document $Initial
        if ([NotepadProbe]::ReadAscii($editor) -cne $Initial -or [NotepadProbe]::Send($editor, 2269, 0) -ne $Wrap) {
            throw 'Notepad++ did not open the expected document and word-wrap setting.'
        }
        if ($Save) {
            $null = [NotepadProbe]::Send($main, 0x111, 44022)  # View > Word Wrap
            if ([NotepadProbe]::Send($editor, 2269, 0) -ne 1) { throw 'Could not enable word wrap.' }
            $null = [NotepadProbe]::Send($editor, 2318, 0)    # SCI_DOCUMENTEND
            $null = [NotepadProbe]::Send($editor, 0x102, 33)  # WM_CHAR (!)
            if ([NotepadProbe]::ReadAscii($editor) -cne "$Initial!") { throw 'Notepad++ did not edit the document.' }
            $null = [NotepadProbe]::Send($main, 0x111, 41006) # File > Save
            Assert-Document $document "$Initial!"
        }
        [NotepadProbe]::PostCommand($main, 41011) # File > Exit
        if (!$app.WaitForExit(15000)) { throw 'Notepad++ did not exit within 15 seconds.' }
        $appExitCode = $app.get_ExitCode()
        if ($appExitCode -ne 0) { throw "Notepad++ exited with code $appExitCode." }
        if (!$launcher.WaitForExit(15000)) { throw 'WinAppImg did not exit within 15 seconds.' }
        if ($launcher.ExitCode -ne 0) { throw "WinAppImg exited with code $($launcher.ExitCode)." }
        if ((Test-Path -LiteralPath $sessionDir) -or (Test-Path -LiteralPath $mount)) {
            throw "Launcher left its temporary directory or mount behind: $sessionDir"
        }
        foreach ($process in $children) {
            if (Get-Process -Id $process.ProcessId -ErrorAction SilentlyContinue) {
                throw "Launcher left $($process.Name) running."
            }
        }
    } finally {
        if (!$launcher.HasExited) {
            $launcher.Kill($true)
            $null = $launcher.WaitForExit(10000)
        }
        if ($app) { $app.Dispose() }
        $launcher.Dispose()
    }
}

function Write-OverlayCreateTrace([string] $Path, [long] $Before) {
    if (!(Test-Path -LiteralPath $Path -PathType Leaf)) { Write-Host 'OVL_TRACE missing'; return }
    $bytes = [IO.File]::ReadAllBytes($Path)
    if ($Before -lt 0 -or $Before -gt $bytes.Length) { Write-Host "OVL_TRACE invalid_boundary bytes=$($bytes.Length)"; return }
    $pending = @{}
    $matched = 0
    foreach ($line in ([Text.Encoding]::UTF8.GetString($bytes, 0, [int]$Before) -split '\r?\n')) {
        if ($line -match '\]:\s+(?:0x)?([0-9A-Fa-f]+):\s+>>Create\b.*?"([^"]+)"') {
            $hint = $Matches[1]
            $leaf = [IO.Path]::GetFileName($Matches[2])
            if ($leaf -match '^[A-Za-z0-9_+.-]{1,80}\.(?:exe|dll|manifest|config|txt)
    $package = Join-Path $PSScriptRoot 'write-temp.exe'
    $data = [IO.Path]::ChangeExtension($package, 'data')
    $before = (Get-FileHash -LiteralPath $package).Hash
    $scratch = $env:TEMP
    $failed = 0
    $done = 0
    $firstFailed = 0
    $relaunchFailed = 0
    $relaunches = 0
    $windowed = $env:WIN_APPIMG_TEST_TRACE_WINDOW -eq '1'
    $planned = if ($windowed) { 24 } else { 80 }
    try {
        foreach ($trial in 1..$planned) {
            $trialScratch = [IO.Directory]::CreateDirectory((Join-Path $scratch "trial-$trial")).FullName
            foreach ($key in 'TEMP', 'TMP', 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA') {
                [Environment]::SetEnvironmentVariable($key, $trialScratch)
            }
            $arm = if ($trial % 2 -eq 0) { 'ntfs-overlay-traced' } else { 'ntfs-overlay-control' }
            $env:WIN_APPIMG_TEST_NTFS_LOWER = '1'
            if ($arm -eq 'ntfs-overlay-traced') {
                $env:WIN_APPIMG_TEST_OVERLAY_TRACE = Join-Path $trialScratch 'overlay-create.log'
            } else {
                Remove-Item Env:WIN_APPIMG_TEST_OVERLAY_TRACE -ErrorAction SilentlyContinue
            }
            $env:WIN_APPIMG_TEST_PAIR_ORDER = if ([math]::Floor(($trial - 1) / 2) % 2 -eq 0) { 'explicit' } else { 'implicit' }
            Write-Host "Trial ${trial}: ARM $arm"
            $trace = Join-Path $trialScratch 'launch-error.txt'
            $env:WIN_APPIMG_TEST_LAUNCH_TRACE = $trace
            $stage = 'first launch / save'
            $done++
            try {
                Invoke-Editor $package 'write-temp' 'original' 0 -Save
                if (Test-Path -LiteralPath $data) { throw 'Transient mode left a persistent data directory.' }
                $stage = 'relaunch'
                $relaunches++
                if ($env:WIN_APPIMG_TEST_OVERLAY_TRACE) {
                    Remove-Item -LiteralPath $env:WIN_APPIMG_TEST_OVERLAY_TRACE -ErrorAction SilentlyContinue
                }
                Invoke-Editor $package 'write-temp' 'original' 0
                if (Test-Path -LiteralPath $data) { throw 'Transient relaunch left a persistent data directory.' }
                if ((Get-FileHash -LiteralPath $package).Hash -ne $before) { throw 'Single-file package changed.' }
                Write-Host "Trial ${trial}: PASS"
            } catch {
                $failed++
                if ($stage -eq 'relaunch') { $relaunchFailed++ } else { $firstFailed++ }
                Write-Host "Trial ${trial}: FAIL ($stage): $($_.Exception.Message)"
                if (Test-Path -LiteralPath $trace -PathType Leaf) {
                    $errorText = (Get-Content -LiteralPath $trace -Raw -Encoding utf8).Trim()
                    Write-Host "Trial ${trial}: LAUNCH_TRACE $errorText"
                } else {
                    Write-Host "Trial ${trial}: LAUNCH_TRACE not written"
                }
                $spawnTrace = [IO.Path]::ChangeExtension($trace, 'spawn.txt')
                if (Test-Path -LiteralPath $spawnTrace -PathType Leaf) {
                    $spawnText = (Get-Content -LiteralPath $spawnTrace -Raw -Encoding utf8).Trim()
                    Write-Host "Trial ${trial}: SPAWN_TRACE $spawnText"
                }
                $pairTrace = [IO.Path]::ChangeExtension($trace, 'pair.txt')
                if (Test-Path -LiteralPath $pairTrace -PathType Leaf) {
                    $pairText = (Get-Content -LiteralPath $pairTrace -Raw -Encoding utf8).Trim()
                    Write-Host "Trial ${trial}: PAIR_TRACE $pairText"
                    if ($env:WIN_APPIMG_TEST_OVERLAY_TRACE -and $pairText -match 'overlay_before_probes_bytes=(\d+)') {
                        Write-OverlayCreateTrace $env:WIN_APPIMG_TEST_OVERLAY_TRACE ([long]$Matches[1])
                    }
                }
                # 不能让残留的持久状态污染后续样本。
                if ((Test-Path -LiteralPath $data) -or (Get-FileHash -LiteralPath $package).Hash -ne $before) { throw }
                if ($windowed -and (Test-Path -LiteralPath $pairTrace -PathType Leaf)) { break }
            }
        }
    } finally {
        $rows.Add('## Repeated Notepad++ --write-temp acceptance (standard Windows account)')
        $rows.Add('')
        $rows.Add("- Failed rounds: $failed / $done (planned: $planned)")
        $rows.Add("- First launch/save failures: $firstFailed / $done")
        $rows.Add("- Relaunch failures: $relaunchFailed / $relaunches")
        $rows.Add('- See the job log for each failure message and any launch dialog.')
        $rows | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
        Write-Host "RESULT failed_rounds=$failed rounds=$done first_failed=$firstFailed relaunch_failed=$relaunchFailed relaunches=$relaunches"
    }
    if ($failed) { throw "$failed of $done write-temp rounds failed." }
    return
}

$rows.Add("## WinAppImg: Notepad++ acceptance ($Phase, standard Windows account)")
$rows.Add('')
$rows.Add('| Mode | First launch | Relaunch | Result |')
$rows.Add('| --- | --- | --- | --- |')
try {
    $modes = if ($Phase -ne 'mounted') { @('fallback') } else { @('write', 'write-temp', 'write-memory') }
    foreach ($mode in $modes) {
        $name = if ($mode -eq 'fallback') { 'write' } else { $mode }
        $package = Join-Path $PSScriptRoot "$name.exe"
        $data = [IO.Path]::ChangeExtension($package, 'data')
        $before = (Get-FileHash -LiteralPath $package).Hash
        try {
            Write-Host "Testing --$mode"
            Invoke-Editor $package $mode 'original' 0 -Save
            if ($mode -eq 'write') {
                Assert-Document (Join-Path $data 'probe.txt') 'original!'
                Invoke-Editor $package $mode 'original!' 1
                $result = 'Document and word wrap retained'
            } else {
                if (Test-Path -LiteralPath $data) { throw 'Transient mode left a persistent data directory.' }
                Invoke-Editor $package $mode 'original' 0
                if (Test-Path -LiteralPath $data) { throw 'Transient relaunch left a persistent data directory.' }
                $result = 'Original document and word wrap restored'
            }
            if ((Get-FileHash -LiteralPath $package).Hash -ne $before) { throw 'Single-file package changed.' }
            $first = if ($mode -eq 'fallback') { 'Extracted, edited and saved without mounting' } else { 'Mounted, edited and saved' }
            $rows.Add("| $mode | $first | $result | Passed; cleaned up; EXE unchanged |")
        } catch {
            $rows.Add("| $mode | See CI log | Not verified | Failed |")
            throw
        }
    }
} finally {
    $rows | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
}
) {
                $pending[$hint] = $leaf
            }
        } elseif ($line -match '\]:\s+(?:0x)?([0-9A-Fa-f]+):\s+<<Create\s+IoStatus=([0-9A-Fa-f]+)') {
            $hint = $Matches[1]
            if ($pending.ContainsKey($hint)) {
                Write-Host "OVL_TRACE leaf=$($pending[$hint]) status=$($Matches[2])"
                $pending.Remove($hint)
                $matched++
                if ($matched -ge 80) { break }
            }
        }
    }
    Write-Host "OVL_TRACE pre_probe_bytes=$Before matched=$matched"
}

if ($Phase -eq 'write-temp-repeat') {
    $package = Join-Path $PSScriptRoot 'write-temp.exe'
    $data = [IO.Path]::ChangeExtension($package, 'data')
    $before = (Get-FileHash -LiteralPath $package).Hash
    $scratch = $env:TEMP
    $failed = 0
    $done = 0
    $firstFailed = 0
    $relaunchFailed = 0
    $relaunches = 0
    $windowed = $env:WIN_APPIMG_TEST_TRACE_WINDOW -eq '1'
    $planned = if ($windowed) { 24 } else { 80 }
    try {
        foreach ($trial in 1..$planned) {
            $trialScratch = [IO.Directory]::CreateDirectory((Join-Path $scratch "trial-$trial")).FullName
            foreach ($key in 'TEMP', 'TMP', 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA') {
                [Environment]::SetEnvironmentVariable($key, $trialScratch)
            }
            $arm = if ($trial % 2 -eq 0) { 'direct-ntfs' } else { 'ntfs-overlay' }
            $env:WIN_APPIMG_TEST_NTFS_LOWER = '1'
            if ($arm -eq 'direct-ntfs') {
                $env:WIN_APPIMG_TEST_DIRECT_NTFS = '1'
            } else {
                Remove-Item Env:WIN_APPIMG_TEST_DIRECT_NTFS -ErrorAction SilentlyContinue
            }
            $env:WIN_APPIMG_TEST_PAIR_ORDER = if ([math]::Floor(($trial - 1) / 2) % 2 -eq 0) { 'explicit' } else { 'implicit' }
            Write-Host "Trial ${trial}: ARM $arm"
            $trace = Join-Path $trialScratch 'launch-error.txt'
            $env:WIN_APPIMG_TEST_LAUNCH_TRACE = $trace
            $stage = 'first launch / save'
            $done++
            try {
                Invoke-Editor $package 'write-temp' 'original' 0 -Save
                if (Test-Path -LiteralPath $data) { throw 'Transient mode left a persistent data directory.' }
                $stage = 'relaunch'
                $relaunches++
                Invoke-Editor $package 'write-temp' 'original' 0
                if (Test-Path -LiteralPath $data) { throw 'Transient relaunch left a persistent data directory.' }
                if ((Get-FileHash -LiteralPath $package).Hash -ne $before) { throw 'Single-file package changed.' }
                Write-Host "Trial ${trial}: PASS"
            } catch {
                $failed++
                if ($stage -eq 'relaunch') { $relaunchFailed++ } else { $firstFailed++ }
                Write-Host "Trial ${trial}: FAIL ($stage): $($_.Exception.Message)"
                if (Test-Path -LiteralPath $trace -PathType Leaf) {
                    $errorText = (Get-Content -LiteralPath $trace -Raw -Encoding utf8).Trim()
                    Write-Host "Trial ${trial}: LAUNCH_TRACE $errorText"
                } else {
                    Write-Host "Trial ${trial}: LAUNCH_TRACE not written"
                }
                $spawnTrace = [IO.Path]::ChangeExtension($trace, 'spawn.txt')
                if (Test-Path -LiteralPath $spawnTrace -PathType Leaf) {
                    $spawnText = (Get-Content -LiteralPath $spawnTrace -Raw -Encoding utf8).Trim()
                    Write-Host "Trial ${trial}: SPAWN_TRACE $spawnText"
                }
                $pairTrace = [IO.Path]::ChangeExtension($trace, 'pair.txt')
                if (Test-Path -LiteralPath $pairTrace -PathType Leaf) {
                    $pairText = (Get-Content -LiteralPath $pairTrace -Raw -Encoding utf8).Trim()
                    Write-Host "Trial ${trial}: PAIR_TRACE $pairText"
                }
                # 不能让残留的持久状态污染后续样本。
                if ((Test-Path -LiteralPath $data) -or (Get-FileHash -LiteralPath $package).Hash -ne $before) { throw }
                if ($windowed -and (Test-Path -LiteralPath $pairTrace -PathType Leaf)) { break }
            }
        }
    } finally {
        $rows.Add('## Repeated Notepad++ --write-temp acceptance (standard Windows account)')
        $rows.Add('')
        $rows.Add("- Failed rounds: $failed / $done (planned: $planned)")
        $rows.Add("- First launch/save failures: $firstFailed / $done")
        $rows.Add("- Relaunch failures: $relaunchFailed / $relaunches")
        $rows.Add('- See the job log for each failure message and any launch dialog.')
        $rows | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
        Write-Host "RESULT failed_rounds=$failed rounds=$done first_failed=$firstFailed relaunch_failed=$relaunchFailed relaunches=$relaunches"
    }
    if ($failed) { throw "$failed of $done write-temp rounds failed." }
    return
}

$rows.Add("## WinAppImg: Notepad++ acceptance ($Phase, standard Windows account)")
$rows.Add('')
$rows.Add('| Mode | First launch | Relaunch | Result |')
$rows.Add('| --- | --- | --- | --- |')
try {
    $modes = if ($Phase -ne 'mounted') { @('fallback') } else { @('write', 'write-temp', 'write-memory') }
    foreach ($mode in $modes) {
        $name = if ($mode -eq 'fallback') { 'write' } else { $mode }
        $package = Join-Path $PSScriptRoot "$name.exe"
        $data = [IO.Path]::ChangeExtension($package, 'data')
        $before = (Get-FileHash -LiteralPath $package).Hash
        try {
            Write-Host "Testing --$mode"
            Invoke-Editor $package $mode 'original' 0 -Save
            if ($mode -eq 'write') {
                Assert-Document (Join-Path $data 'probe.txt') 'original!'
                Invoke-Editor $package $mode 'original!' 1
                $result = 'Document and word wrap retained'
            } else {
                if (Test-Path -LiteralPath $data) { throw 'Transient mode left a persistent data directory.' }
                Invoke-Editor $package $mode 'original' 0
                if (Test-Path -LiteralPath $data) { throw 'Transient relaunch left a persistent data directory.' }
                $result = 'Original document and word wrap restored'
            }
            if ((Get-FileHash -LiteralPath $package).Hash -ne $before) { throw 'Single-file package changed.' }
            $first = if ($mode -eq 'fallback') { 'Extracted, edited and saved without mounting' } else { 'Mounted, edited and saved' }
            $rows.Add("| $mode | $first | $result | Passed; cleaned up; EXE unchanged |")
        } catch {
            $rows.Add("| $mode | See CI log | Not verified | Failed |")
            throw
        }
    }
} finally {
    $rows | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
}
