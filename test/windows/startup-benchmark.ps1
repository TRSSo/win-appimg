# Called by notepad-worker.ps1 after it verifies the standard account and loads NotepadProbe.
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class StartupTracePath
{
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFile(string path, uint access, uint share,
        IntPtr security, uint disposition, uint flags, IntPtr template);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetFinalPathNameByHandle(SafeFileHandle handle, StringBuilder path, uint size, uint flags);

    [DllImport("kernel32.dll")]
    public static extern uint GetLogicalDrives();

    public static string NtName(string path)
    {
        using (var file = CreateFile(path, 0x80, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero))
        {
            if (file.IsInvalid) return "";
            var text = new StringBuilder(32768);
            uint count = GetFinalPathNameByHandle(file, text, (uint)text.Capacity, 0x0a);
            return count > 0 && count < text.Capacity ? text.ToString() : "";
        }
    }
}
'@
$arms = @('write-memory', 'write-memory-direct')
$repetitions = 16
$settingsRoot = Join-Path $PSScriptRoot 'benchmark-settings'
$directFixture = Join-Path $PSScriptRoot 'benchmark-direct'
foreach ($mode in $arms) {
    $settings = [IO.Directory]::CreateDirectory((Join-Path $settingsRoot $mode)).FullName
    Copy-Item -LiteralPath (Join-Path $directFixture 'config.xml') -Destination $settings
    Copy-Item -LiteralPath (Join-Path $directFixture 'langs.model.xml') -Destination (Join-Path $settings 'langs.xml')
}

function Measure-Startup([string] $Mode) {
    $isMemory = $Mode -ne 'write-temp'
    $directUpper = $Mode -eq 'write-memory-direct'
    $driveMask = [StartupTracePath]::GetLogicalDrives()
    $package = if ($isMemory) { 'write-memory' } else { 'write-temp' }
    $program = Join-Path $PSScriptRoot "benchmark-$package.exe"
    $info = [Diagnostics.ProcessStartInfo]::new($program)
    $info.WorkingDirectory = $PSScriptRoot
    $info.Environment['WIN_APPIMG_TEST_OVLFS_PATH'] = Join-Path $PSScriptRoot 'ovlfs.exe'
    $overlayError = Join-Path $env:TEMP 'overlay-error.txt'
    if (Test-Path -LiteralPath $overlayError) { Remove-Item -LiteralPath $overlayError }
    $info.Environment['WIN_APPIMG_TEST_OVLFS_ERROR'] = $overlayError
    $info.Environment['WIN_APPIMG_TEST_DIRECT_UPPER'] = if ($directUpper) { '1' } else { '0' }
    $trace = Join-Path $env:TEMP 'launch-phase.csv'
    if (Test-Path -LiteralPath $trace) { Remove-Item -LiteralPath $trace }
    $info.Environment['WIN_APPIMG_TEST_STARTUP_TRACE'] = $trace
    $errorFile = Join-Path $env:TEMP 'launch-error.txt'
    if (Test-Path -LiteralPath $errorFile) { Remove-Item -LiteralPath $errorFile }
    $info.Environment['WIN_APPIMG_TEST_STARTUP_ERROR'] = $errorFile
    # Notepad++ needs writable settings even when its executable/image is read-only.
    $info.ArgumentList.Add("-settingsDir=$(Join-Path $settingsRoot $Mode)")
    $info.UseShellExecute = $false
    if ([NotepadProbe]::FindReadyWindow('probe.txt', 'original') -ne [IntPtr]::Zero) {
        throw 'A previous benchmark window is still open.'
    }

    $app = $null
    $launchUtc = [DateTime]::UtcNow
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $launcher = [Diagnostics.Process]::Start($info)
    try {
        do {
            $window = [NotepadProbe]::FindReadyWindow('probe.txt', 'original')
            if ($window -ne [IntPtr]::Zero) { break }
            if (Test-Path -LiteralPath $errorFile) {
                $detail = Get-Content -LiteralPath $errorFile -Raw
                if ($detail) {
                    $partial = if (Test-Path -LiteralPath $trace) { (Get-Content -LiteralPath $trace) -join '; ' } else { 'none' }
                    $overlayDetail = if (Test-Path -LiteralPath $overlayError) { Get-Content -LiteralPath $overlayError -Raw } else { 'none' }
                    throw "Launcher reported ${detail}; OverlayFS: $overlayDetail; phase trace: $partial"
                }
            }
            if ($launcher.HasExited) { throw "$Mode exited before the document was ready." }
            Start-Sleep -Milliseconds 10
        } while ($clock.ElapsedMilliseconds -lt 20000)
        $clock.Stop()
        $readyUtc = [DateTime]::UtcNow
        if ($window -eq [IntPtr]::Zero) {
            $seen = @(Get-CimInstance Win32_Process -Filter "ProcessId = $($launcher.Id) OR ParentProcessId = $($launcher.Id)" |
                ForEach-Object { "$($_.Name) [$([NotepadProbe]::WindowTitles($_.ProcessId))] $($_.CommandLine)" })
            throw "$Mode did not load the document within 20 seconds. Processes and visible windows: $($seen -join '; ')"
        }
        $readyMs = ($readyUtc - $launchUtc).TotalMilliseconds
        if ([Math]::Abs(($readyUtc - $launchUtc).TotalMilliseconds - $clock.Elapsed.TotalMilliseconds) -gt 20) {
            throw 'Wall clock moved during the startup sample; process boundaries are not comparable.'
        }

        # Validate the window/process and mount topology after stopping the timer.
        $pidSeen = [NotepadProbe]::WindowPid($window)
        $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($launcher.Id)")
        $editor = $children | Where-Object { $_.ProcessId -eq $pidSeen -and $_.Name -eq 'notepad++.exe' }
        if (!$editor -or 'dwarfs.exe' -notin $children.Name -or
            'ovlfs.exe' -notin $children.Name -or
            ('memfs-x64.exe' -in $children.Name) -ne ($isMemory)) {
            throw "Unexpected process topology for $Mode."
        }
        $root = Split-Path -Parent $editor.ExecutablePath
        $session = Split-Path -Parent $root
        if ((Split-Path -Parent $session) -ine $env:TEMP -or
            !([IO.File]::GetAttributes($root) -band [IO.FileAttributes]::ReparsePoint) -or
            !$editor.CommandLine.Contains((Join-Path $root 'probe.txt'), [StringComparison]::OrdinalIgnoreCase)) {
            throw "Expected document on a mounted directory for $Mode."
        }
        $app = [Diagnostics.Process]::GetProcessById($pidSeen)
        $null = $app.Handle
        $ovl = $children | Where-Object Name -eq 'ovlfs.exe'
        $mem = $children | Where-Object Name -eq 'memfs-x64.exe'
        if ($mem.CommandLine -notmatch '(?:^|\s)-m\s+([A-Za-z0-9_-]{6})(?:\s|$)') {
            throw 'MemFS was not mounted to a relative directory.'
        }
        $upperRoot = Join-Path $session $Matches[1]
        if ($ovl.CommandLine -notmatch '(?:^|\s)-l\s+([A-Za-z0-9_-]+)\s+-u\s+(\S+)(?:\s|$)') {
            throw "Unexpected OverlayFS lower/upper args for $Mode."
        }
        $lowerRoot = Join-Path $session $Matches[1]
        $upperArg = $Matches[2]
        $upperNt = [StartupTracePath]::NtName($upperRoot)
        if (!$upperNt) { throw 'Could not confirm the upper NT device identity.' }
        $expectedUpper = if ($directUpper) { '\\?\GLOBALROOT' + $upperNt.TrimEnd('\') + '\' } else { Split-Path -Leaf $upperRoot }
        if ($upperArg -ine $expectedUpper -or [StartupTracePath]::GetLogicalDrives() -ne $driveMask) {
            throw "Unexpected upper path or new drive letter for $Mode."
        }
        # Validate create/rename/read/delete after the timing window, including backing-layer identity.
        $first = Join-Path $root 'direct-upper-probe.tmp'
        $second = Join-Path $root 'direct-upper-renamed.tmp'
        $backing = Join-Path $upperRoot 'direct-upper-renamed.tmp'
        [IO.File]::WriteAllText($first, 'upper diagnostic')
        [IO.File]::Move($first, $second)
        if ([IO.File]::ReadAllText($second) -cne 'upper diagnostic' -or
            [IO.File]::ReadAllText($backing) -cne 'upper diagnostic' -or
            [IO.File]::Exists((Join-Path $lowerRoot 'direct-upper-renamed.tmp'))) {
            throw 'Writes did not reach the intended MemFS upper.'
        }
        [IO.File]::Delete($second)
        if ([IO.File]::Exists($second) -or [IO.File]::Exists($backing)) { throw 'Mounted delete did not reach the upper.' }
        $traceWindow = @{
            upper = $upperRoot
            lower = $lowerRoot
            upperNt = $upperNt
            lowerNt = [StartupTracePath]::NtName($lowerRoot)
            mode = $Mode
            fromTicks = $app.StartTime.ToUniversalTime().Ticks
            untilTicks = $readyUtc.Ticks
            app = [int]$pidSeen
            overlay = [int]($children | Where-Object Name -eq 'ovlfs.exe').ProcessId
            dwarfs = [int]($children | Where-Object Name -eq 'dwarfs.exe').ProcessId
            memfs = [int]($children | Where-Object Name -eq 'memfs-x64.exe').ProcessId
        }
        [NotepadProbe]::PostCommand($window, 41011)
        if (!$app.WaitForExit(15000) -or $app.get_ExitCode() -ne 0) { throw "$Mode editor did not exit cleanly." }
        if (!$launcher.WaitForExit(15000) -or $launcher.get_ExitCode() -ne 0 -or (Test-Path -LiteralPath $session)) {
            throw "$Mode launcher did not clean up."
        }
        $marks = [ordered]@{}
        $last = 0.0
        $launchMicros = ($launchUtc.Ticks - [datetime]::UnixEpoch.Ticks) / 10.0
        foreach ($line in Get-Content -LiteralPath $trace) {
            $name, $event, $micros = $line.Split(',')
            $offset = ([long]$micros - $launchMicros) / 1000.0
            $key = "$name-$event"
            if ($offset -lt $last -or $offset -gt $readyMs + 2 -or $marks.Contains($key)) {
                throw "Invalid trace for ${Mode}: $line at $offset ms (previous $last, document $readyMs)."
            }
            $last = $offset
            $marks[$key] = $offset
        }
        $expected = @('dwarfs-start', 'dwarfs-ready')
        if ($isMemory) { $expected += @('memfs-start', 'memfs-ready') }
        $expected += @('overlay-start', 'overlay-ready', 'app-start', 'app-ready')
        if (($marks.Keys -join ',') -cne ($expected -join ',')) { throw "Unexpected phase sequence for ${Mode}: $($marks.Keys -join ',')." }
        return [ordered]@{
            window = $traceWindow
            startup_ms = $readyMs
            pre_mount_ms = $marks['dwarfs-start']
            dwarfs_ms = $marks['dwarfs-ready'] - $marks['dwarfs-start']
            memfs_ms = if ($isMemory) { $marks['memfs-ready'] - $marks['memfs-start'] } else { 0.0 }
            overlay_ms = $marks['overlay-ready'] - $marks['overlay-start']
            app_create_ms = $marks['app-ready'] - $marks['app-start']
            document_ms = $readyMs - $marks['app-ready']
            handoff_ms = if ($isMemory) {
                ($marks['memfs-start'] - $marks['dwarfs-ready']) + ($marks['overlay-start'] - $marks['memfs-ready']) + ($marks['app-start'] - $marks['overlay-ready'])
            } else { ($marks['overlay-start'] - $marks['dwarfs-ready']) + ($marks['app-start'] - $marks['overlay-ready']) }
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

function Format-Ms([double] $Value) { $Value.ToString('F1', [Globalization.CultureInfo]::InvariantCulture) }

# Prime each path once; then rotate arm order so no mode is always first or last.
foreach ($mode in $arms) {
    Write-Host "Warming up $mode"
    $null = Measure-Startup $mode
}
$samples = [Collections.Generic.List[object]]::new()
$failures = [Collections.Generic.List[object]]::new()
$scratch = $env:TEMP
for ($round = 0; $round -lt $repetitions; $round++) {
    for ($i = 0; $i -lt $arms.Count; $i++) {
        $mode = $arms[($i + $round) % $arms.Count]
        $sessionTemp = [IO.Directory]::CreateDirectory((Join-Path $scratch ('upper-sample-{0:D3}' -f ($round * $arms.Count + $i)))).FullName
        foreach ($key in 'TEMP', 'TMP', 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA') {
            [Environment]::SetEnvironmentVariable($key, $sessionTemp)
        }
        try {
            $measurement = Measure-Startup $mode
        } catch {
            $failure = [pscustomobject]@{ mode = $mode; round = $round + 1; error = $_.Exception.Message }
            $failures.Add($failure)
            Write-Host ('PHASE_ERROR ' + ($failure | ConvertTo-Json -Compress))
            continue
        }
        $measurement.window['round'] = $round + 1
        Add-Content -LiteralPath (Join-Path $PSScriptRoot 'trace-windows.jsonl') -Value ($measurement.window | ConvertTo-Json -Compress)
        $measurement.Remove('window')
        $row = [ordered]@{ round = $round + 1; mode = $mode }
        foreach ($key in $measurement.Keys) {
            $row[$key] = if ($null -ne $measurement[$key]) { Format-Ms $measurement[$key] } else { '' }
        }
        $samples.Add([pscustomobject]$row)
        Write-Host ('PHASE ' + ([pscustomobject]$row | ConvertTo-Json -Compress))
    }
}
$result = [Collections.Generic.List[string]]::new()
$result.Add('## Notepad++ startup phases: temporary NTFS vs MemFS')
$result.Add('')
$result.Add('Same Windows runner, standard user, same Notepad++ fixture and runtime, fresh mounts and warmed disk cache. Each mount phase starts before spawning its helper and ends when root enumeration succeeds (including the 10 ms polling). App setup ends after resuming the process; document time ends when the expected document is visible. The zero MemFS time in temp mode means no MemFS process.')
$result.Add('')
$result.Add('| Mode | Phase | Median (ms) | P95 (ms) | Samples |')
$result.Add('| --- | --- | ---: | ---: | ---: |')
foreach ($mode in $arms) {
    $rows = @($samples | Where-Object mode -eq $mode)
    if ($rows.Count -eq 0) { continue }
    foreach ($phase in 'startup_ms', 'pre_mount_ms', 'dwarfs_ms', 'memfs_ms', 'overlay_ms', 'app_create_ms', 'document_ms', 'handoff_ms') {
        $sorted = @($rows | ForEach-Object { [double]::Parse($_.$phase, [Globalization.CultureInfo]::InvariantCulture) } | Sort-Object)
        $mid = [int][Math]::Floor($rows.Count / 2)
        $med = if ($rows.Count % 2) { $sorted[$mid] } else { ($sorted[$mid - 1] + $sorted[$mid]) / 2 }
        $p95 = $sorted[[int][Math]::Ceiling($rows.Count * .95) - 1]
        $result.Add("| $mode | $phase | $(Format-Ms $med) | $(Format-Ms $p95) | $($rows.Count) |")
    }
}
$result | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8

if ($failures.Count) { throw "$($failures.Count) launch attempts failed; see PHASE_ERROR rows. Timings include successful attempts only." }
