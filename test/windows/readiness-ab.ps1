$ErrorActionPreference = 'Stop'
$arms = @('before-internal', 'after-internal', 'before-external', 'after-external')
$repetitions = 40
$settingsRoot = Join-Path $PSScriptRoot 'benchmark-settings'
$external = Join-Path $PSScriptRoot 'external-editor'
$scratch = $env:TEMP
foreach ($mode in $arms) {
    $settings = [IO.Directory]::CreateDirectory((Join-Path $settingsRoot $mode)).FullName
    Copy-Item -LiteralPath (Join-Path $external 'config.xml') -Destination $settings
    Copy-Item -LiteralPath (Join-Path $external 'langs.model.xml') -Destination (Join-Path $settings 'langs.xml')
}

function Measure-Startup([string] $Mode) {
    $program = Join-Path $PSScriptRoot "readiness-$Mode.exe"
    $info = [Diagnostics.ProcessStartInfo]::new($program)
    $info.WorkingDirectory = $PSScriptRoot
    $trace = Join-Path $env:TEMP 'startup-error.txt'
    $info.Environment['WIN_APPIMG_TEST_STARTUP_ERROR'] = $trace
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
            if (Test-Path -LiteralPath $trace) {
                $code = [string](Get-Content -LiteralPath $trace -Raw)
                if ($code -match '^\d+$') { return @{ code = [int]$code; startup_ms = $null; overlay_to_app_ms = $null } }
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
        $readyMs = $clock.Elapsed.TotalMilliseconds
        if ([Math]::Abs(($readyUtc - $launchUtc).TotalMilliseconds - $readyMs) -gt 20) {
            throw 'Wall clock moved during the startup sample; process boundaries are not comparable.'
        }

        # Validate the window/process and mount topology after stopping the timer.
        $pidSeen = [NotepadProbe]::WindowPid($window)
        $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($launcher.Id)")
        $editor = $children | Where-Object { $_.ProcessId -eq $pidSeen -and $_.Name -eq 'notepad++.exe' }
        $overlay = $children | Where-Object Name -eq 'ovlfs.exe' | Select-Object -First 1
        if (!$editor -or !$overlay -or 'dwarfs.exe' -notin $children.Name -or
            $overlay.CommandLine -notmatch '(?:^|\s)-m\s+([A-Za-z0-9_-]+)(?:\s|$)') {
            throw "Unexpected process topology for $Mode."
        }
        $mountName = $Matches[1]
        $roots = @(Get-ChildItem -LiteralPath $env:TEMP -Directory -Force | ForEach-Object {
            $candidate = Join-Path $_.FullName $mountName
            if ([IO.File]::Exists((Join-Path $candidate 'probe.txt'))) { $candidate }
        })
        if ($roots.Count -ne 1) { throw "Expected one mounted directory for $Mode." }
        $root = $roots[0]
        $session = Split-Path -Parent $root
        $expectedExe = if ($Mode.EndsWith('-external')) { Join-Path $external 'notepad++.exe' } else { Join-Path $root 'notepad++.exe' }
        if ($editor.ExecutablePath -ine $expectedExe -or
            !([IO.File]::GetAttributes($root) -band [IO.FileAttributes]::ReparsePoint) -or
            !$editor.CommandLine.Contains((Join-Path $root 'probe.txt'), [StringComparison]::OrdinalIgnoreCase)) {
            throw "Unexpected EXE or document location for $Mode."
        }
        $app = [Diagnostics.Process]::GetProcessById($pidSeen)
        # Keep the OS process handle open so ExitCode remains readable after File > Exit.
        $null = $app.Handle
        $overlayProc = [Diagnostics.Process]::GetProcessById($overlay.ProcessId)
        try {
            $sample = @{
                code = 0
                startup_ms = $readyMs
                overlay_to_app_ms = ($app.StartTime - $overlayProc.StartTime).TotalMilliseconds
            }
        } finally { $overlayProc.Dispose() }
        [NotepadProbe]::PostCommand($window, 41011)
        if (!$app.WaitForExit(15000) -or $app.get_ExitCode() -ne 0) { throw "$Mode editor did not exit cleanly." }
        if (!$launcher.WaitForExit(15000) -or $launcher.get_ExitCode() -ne 0 -or (Test-Path -LiteralPath $session)) {
            throw "$Mode launcher did not clean up."
        }
        return $sample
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
function Get-Percentile($Values, [double] $Quantile) {
    $sorted = @($Values | Sort-Object)
    if ($sorted.Count -eq 0) { return '—' }
    return (Format-Ms $sorted[[Math]::Max(0, [Math]::Ceiling($Quantile * $sorted.Count) - 1)])
}

$samples = [Collections.Generic.List[object]]::new()
for ($round = 0; $round -lt $repetitions; $round++) {
    for ($i = 0; $i -lt $arms.Count; $i++) {
        $arm = $arms[($i + $round) % $arms.Count]
        $sessionTemp = [IO.Directory]::CreateDirectory((Join-Path $scratch ('sample-{0:D4}' -f ($round * $arms.Count + $i)))).FullName
        foreach ($key in 'TEMP', 'TMP', 'HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA') {
            [Environment]::SetEnvironmentVariable($key, $sessionTemp)
        }
        try {
            $sample = Measure-Startup $arm
            $status = if ($sample.code -eq 0) { 'ok' } else { 'create-error' }
        } catch {
            $sample = @{ code = $null; startup_ms = $null; overlay_to_app_ms = $null }
            $status = 'harness-error'
            Write-Host "SampleError arm=$arm round=$($round+1) $($_.Exception.Message)"
        }
        $row = [pscustomobject]@{ arm = $arm; round = $round + 1; status = $status; code = $sample.code; ready = $sample.startup_ms; overlay_to_app = $sample.overlay_to_app_ms }
        $samples.Add($row)
        $ms = if ($null -ne $row.ready) { Format-Ms $row.ready } else { '-' }
        $helper = if ($null -ne $row.overlay_to_app) { Format-Ms $row.overlay_to_app } else { '-' }
        Write-Host "AB arm=$arm round=$($row.round) status=$status code=$($row.code) ready_ms=$ms overlay_to_app_ms=$helper"
    }
}
$report = [Collections.Generic.List[string]]::new()
$report.Add('## Mount readiness A/B (ordinary Windows user)')
$report.Add('')
$report.Add('Same runner, application and bundled runtime. Every trial creates a new mount and process. OS disk caches are not flushed. Failures are excluded from latency percentiles, not from failure counts.')
$report.Add('')
$report.Add('| Arm | Attempts | Create error 2 | Other errors | Ready median / P95 (ms) | Overlay → app median / P95 (ms) |')
$report.Add('| --- | ---: | ---: | ---: | ---: | ---: |')
foreach ($arm in $arms) {
    $rows = @($samples | Where-Object arm -eq $arm)
    $ok = @($rows | Where-Object status -eq 'ok')
    $two = @($rows | Where-Object { $_.status -eq 'create-error' -and $_.code -eq 2 }).Count
    $other = $rows.Count - $ok.Count - $two
    $report.Add("| $arm | $($rows.Count) | $two | $other | $(Get-Percentile $ok.ready .5) / $(Get-Percentile $ok.ready .95) | $(Get-Percentile $ok.overlay_to_app .5) / $(Get-Percentile $ok.overlay_to_app .95) |")
}
$report | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
if ($samples | Where-Object { $_.arm.StartsWith('after-') -and $_.status -ne 'ok' }) { throw 'At least one revised arm failed; see AB records.' }
