[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $ExpectedSid,
    [Parameter(Mandatory)] [ValidateSet('fallback', 'outdated', 'mounted', 'benchmark')] [string] $Phase,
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
    $driveMask = [NotepadProbe]::GetLogicalDrives()
    $launcher = Start-Process -FilePath $Package -PassThru
    $app = $null
    $declinedInstall = $false
    $acceptedCompat = $false
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(60)
        $children = @()
        $editor = [IntPtr]::Zero
        do {
            if ($launcher.HasExited) { throw "Launcher exited during startup: $($launcher.ExitCode)" }
            if ($Mode -eq 'fallback' -and !$app) {
                if ([NotepadProbe]::TryChooseDialog($launcher.Id, 'Install dependency', '依赖安装提示', 2)) {
                    $declinedInstall = $true
                } elseif ($declinedInstall -and [NotepadProbe]::TryChooseDialog($launcher.Id, 'Compatibility mode', '兼容模式提示', 1)) {
                    $acceptedCompat = $true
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
            throw "Notepad++ did not open probe.txt (install declined: $declinedInstall; compatibility accepted: $acceptedCompat). Launcher children: $names. Visible launcher windows: $([NotepadProbe]::WindowTitles($launcher.Id))"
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
        } else {
            $overlay = $children | Where-Object Name -eq 'ovlfs.exe' | Select-Object -First 1
            $memfs = $children | Where-Object Name -eq 'memfs-x64.exe' | Select-Object -First 1
            if (!$overlay -or 'dwarfs.exe' -notin $children.Name -or [bool]$memfs -ne ($Mode -eq 'write-memory')) {
                throw 'Expected DwarFS/OverlayFS/MemFS process topology not found; extraction does not count.'
            }
            $mountArgument = '(?:^|\s)-m\s+(?:"([^"]+)"|(\S+))(?:\s|$)'
            if ($overlay.CommandLine -notmatch $mountArgument) {
                throw 'Could not identify OverlayFS mount point from its command line.'
            }
            $mount = if ($Matches[1]) { $Matches[1] } else { $Matches[2] }
            if (![IO.Path]::IsPathFullyQualified($mount)) {
                throw 'Expected an absolute OverlayFS directory mount.'
            }
            $volumeRoot = '\\\\\?\\GLOBALROOT\\Device\\Volume\{[0-9a-f-]+\}\\'
            if ($overlay.CommandLine -notmatch "(?:^|\s)-l\s+$volumeRoot(?:\s|$)" -or
                [NotepadProbe]::GetLogicalDrives() -ne $driveMask) {
                throw 'Expected the DwarFS lower device root without a new drive letter.'
            }
            if ($Mode -eq 'write-memory') {
                if ($memfs.CommandLine -notmatch $mountArgument) {
                    throw 'Could not identify MemFS mount point from its command line.'
                }
                $memoryMount = if ($Matches[1]) { $Matches[1] } else { $Matches[2] }
                if (![IO.Path]::IsPathFullyQualified($memoryMount) -or
                    (Split-Path -Parent $memoryMount) -ine (Split-Path -Parent $mount) -or
                    !([IO.File]::GetAttributes($memoryMount) -band [IO.FileAttributes]::ReparsePoint) -or
                    $overlay.CommandLine -notmatch "(?:^|\s)-u\s+$volumeRoot(?:\s|$)" -or
                    [NotepadProbe]::GetLogicalDrives() -ne $driveMask) {
                    throw 'Expected the MemFS upper device root with directory mounts and no new drive letters.'
                }
            } elseif ($overlay.CommandLine -match "(?:^|\s)-u\s+$volumeRoot(?:\s|$)") {
                throw 'Non-memory writable mode should keep its original upper path.'
            }
            $sessionDir = Split-Path -Parent $mount
            if ((Split-Path -Parent $sessionDir) -ine $env:TEMP) {
                throw 'OverlayFS directory mount is outside the launcher temporary session.'
            }
            $document = Join-Path $mount 'probe.txt'
            if (!([IO.File]::GetAttributes($mount) -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'The app root is not a mounted directory.'
            }
            if (!$appInfo.CommandLine.Contains($document, [StringComparison]::OrdinalIgnoreCase)) {
                throw 'Notepad++ was not launched with the document on OverlayFS.'
            }
            if ($Mode -eq 'external-write-temp' -and
                $appInfo.ExecutablePath -ine (Join-Path $PSScriptRoot 'external-editor/notepad++.exe')) {
                throw 'Expected to launch Notepad++ outside the mounted image.'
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
        if (!$app.WaitForExit(20000)) { throw 'Notepad++ did not exit within 20 seconds.' }
        $appExitCode = $app.get_ExitCode()
        if ($appExitCode -ne 0) { throw "Notepad++ exited with code $appExitCode." }
        if (!$launcher.WaitForExit(20000)) { throw 'WinAppImg did not exit within 20 seconds.' }
        if ($launcher.ExitCode -ne 0) { throw "WinAppImg exited with code $($launcher.ExitCode)." }
        for ($cleanupAttempt = 0; $cleanupAttempt -lt 20; $cleanupAttempt++) {
            if (!(Test-Path -LiteralPath $sessionDir) -and !(Test-Path -LiteralPath $mount)) { break }
            Start-Sleep -Milliseconds 50
        }
        if ((Test-Path -LiteralPath $sessionDir) -or (Test-Path -LiteralPath $mount)) {
            throw "Launcher left its temporary directory or mount behind: $sessionDir"
        }
        foreach ($process in $children) {
            if (Get-CimInstance Win32_Process -Filter "ProcessId = $($process.ProcessId) AND ParentProcessId = $($launcher.Id)" -ErrorAction SilentlyContinue) {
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

$rows.Add("## WinAppImg: Notepad++ acceptance ($Phase, standard Windows account)")
$rows.Add('')
$rows.Add('| Mode | First launch | Relaunch | Result |')
$rows.Add('| --- | --- | --- | --- |')
try {
    $modes = if ($Phase -ne 'mounted') { @('fallback') } else { @('write', 'write-temp', 'write-memory', 'external-write-temp') }
    foreach ($mode in $modes) {
        $name = if ($mode -eq 'fallback') { 'write' } else { $mode }
        $package = Join-Path $PSScriptRoot "$name.exe"
        $data = [IO.Path]::ChangeExtension($package, 'data')
        $before = (Get-FileHash -LiteralPath $package).Hash
        try {
            Write-Host "Testing --$mode"
            $external = $mode -eq 'external-write-temp'
            Invoke-Editor $package $mode 'original' 0 -Save:(!$external)
            if ($mode -eq 'write') {
                Assert-Document (Join-Path $data 'probe.txt') 'original!'
                Invoke-Editor $package $mode 'original!' 1
                $result = 'Document and word wrap retained'
            } else {
                if (Test-Path -LiteralPath $data) { throw 'Transient mode left a persistent data directory.' }
                Invoke-Editor $package $mode 'original' 0
                if (Test-Path -LiteralPath $data) { throw 'Transient relaunch left a persistent data directory.' }
                $result = if ($external) { 'External EXE reads the mounted document again' } else { 'Original document and word wrap restored' }
            }
            if ((Get-FileHash -LiteralPath $package).Hash -ne $before) { throw 'Single-file package changed.' }
            $first = if ($mode -eq 'fallback') { 'Extracted, edited and saved without mounting' }
                elseif ($external) { 'External EXE reads the mounted document' }
                else { 'Mounted, edited and saved' }
            $rows.Add("| $mode | $first | $result | Passed; cleaned up; EXE unchanged |")
        } catch {
            $rows.Add("| $mode | See CI log | Not verified | Failed |")
            throw
        }
    }
} finally {
    $rows | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
}
