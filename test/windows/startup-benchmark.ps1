# Called by notepad-worker.ps1 after it verifies the standard account and loads NotepadProbe.
$ErrorActionPreference = 'Stop'
$mountedModes = @('read-only', 'write', 'write-temp', 'write-memory')
$arms = @('direct')
foreach ($mode in $mountedModes) { $arms += @($mode, "$mode-10ms") }
$repetitions = 7
$settingsRoot = Join-Path $PSScriptRoot 'benchmark-settings'
$directFixture = Join-Path $PSScriptRoot 'benchmark-direct'
foreach ($mode in $arms) {
    $settings = [IO.Directory]::CreateDirectory((Join-Path $settingsRoot $mode)).FullName
    Copy-Item -LiteralPath (Join-Path $directFixture 'config.xml') -Destination $settings
    Copy-Item -LiteralPath (Join-Path $directFixture 'langs.model.xml') -Destination (Join-Path $settings 'langs.xml')
}

function Get-ProcessOffset([int] $ProcessId, [datetime] $LaunchUtc) {
    $proc = [Diagnostics.Process]::GetProcessById($ProcessId)
    try {
        return ($proc.StartTime.ToUniversalTime() - $LaunchUtc).TotalMilliseconds
    } finally {
        $proc.Dispose()
    }
}

function Measure-Startup([string] $Mode) {
    $direct = $Mode -eq 'direct'
    $launchMode = $Mode -replace '-10ms$', ''
    $experimental = $Mode -ne $launchMode
    $errorPath = Join-Path $settingsRoot "$Mode-launch-error.txt"
    Remove-Item -LiteralPath $errorPath -Force -ErrorAction SilentlyContinue
    if ($direct) {
        $root = Join-Path $PSScriptRoot 'benchmark-direct'
        $program = Join-Path $root 'notepad++.exe'
        $info = [Diagnostics.ProcessStartInfo]::new($program)
        $info.WorkingDirectory = $root
        foreach ($arg in '-multiInst', '-nosession', (Join-Path $root 'probe.txt')) { $info.ArgumentList.Add($arg) }
    } else {
        $program = Join-Path $PSScriptRoot "benchmark-$Mode.exe"
        $info = [Diagnostics.ProcessStartInfo]::new($program)
        $info.WorkingDirectory = $PSScriptRoot
    }
    # Notepad++ needs writable settings even when its executable/image is read-only.
    $info.ArgumentList.Add("-settingsDir=$(Join-Path $settingsRoot $Mode)")
    $info.Environment['WIN_APPIMG_BENCH_LAUNCH_ERROR'] = $errorPath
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
            if ($launcher.HasExited -or [IO.File]::Exists($errorPath)) { break }
            Start-Sleep -Milliseconds 10
        } while ($clock.ElapsedMilliseconds -lt 20000)
        $clock.Stop()
        $readyUtc = [DateTime]::UtcNow
        if ($window -eq [IntPtr]::Zero -and $experimental -and [IO.File]::Exists($errorPath)) {
            Start-Sleep -Milliseconds 30 # Let the experimental launcher finish writing the failure record.
            $failure = ((Get-Content -Raw -LiteralPath $errorPath) -replace '\s+', ' ').Trim()
            if (!$failure) { throw "The experimental launcher recorded an empty failure for $Mode." }
            return [ordered]@{
                startup_ms = $null
                to_first_process_ms = $null
                dwarfs_to_next_ms = $null
                memfs_to_overlay_ms = $null
                overlay_to_app_ms = $null
                app_to_document_ms = $null
                failure = $failure
            }
        }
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
        if ($direct) {
            if ($pidSeen -ne $launcher.Id) { throw 'Direct-control window belongs to a different process.' }
            $app = $launcher
        } else {
            $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($launcher.Id)")
            $editor = $children | Where-Object { $_.ProcessId -eq $pidSeen -and $_.Name -eq 'notepad++.exe' }
            if (!$editor -or 'dwarfs.exe' -notin $children.Name -or
                ('ovlfs.exe' -in $children.Name) -ne ($launchMode -ne 'read-only') -or
                ('memfs-x64.exe' -in $children.Name) -ne ($launchMode -eq 'write-memory')) {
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
        }
        $null = $app.Handle
        $appOffset = ($app.StartTime.ToUniversalTime() - $launchUtc).TotalMilliseconds
        $marks = [ordered]@{}
        if (!$direct) {
            $helperNames = @('dwarfs.exe')
            if ($launchMode -eq 'write-memory') { $helperNames += 'memfs-x64.exe' }
            if ($launchMode -ne 'read-only') { $helperNames += 'ovlfs.exe' }
            foreach ($file in $helperNames) {
                $helper = @($children | Where-Object Name -eq $file)
                if ($helper.Count -ne 1) { throw "Expected one $file process for $Mode." }
                $marks[$file] = Get-ProcessOffset $helper[0].ProcessId $launchUtc
            }
        }
        $marks['app'] = $appOffset
        $prior = 0.0
        foreach ($offset in $marks.Values) {
            if ($offset -lt $prior -or $offset -gt $readyMs) {
                throw "Out-of-order process creation time for ${Mode}: $($marks.Values -join ', '); ready at $readyMs ms."
            }
            $prior = $offset
        }
        $nextAfterDwarfs = if ($marks.Contains('memfs-x64.exe')) { $marks['memfs-x64.exe'] } elseif ($marks.Contains('ovlfs.exe')) { $marks['ovlfs.exe'] } else { $appOffset }
        $sample = [ordered]@{
            startup_ms = $readyMs
            to_first_process_ms = $marks.Values | Select-Object -First 1
            dwarfs_to_next_ms = if (!$direct) { $nextAfterDwarfs - $marks['dwarfs.exe'] } else { $null }
            memfs_to_overlay_ms = if ($marks.Contains('memfs-x64.exe')) { $marks['ovlfs.exe'] - $marks['memfs-x64.exe'] } else { $null }
            overlay_to_app_ms = if ($marks.Contains('ovlfs.exe')) { $appOffset - $marks['ovlfs.exe'] } else { $null }
            app_to_document_ms = $readyMs - $appOffset
            failure = ''
        }
        [NotepadProbe]::PostCommand($window, 41011)
        if (!$app.WaitForExit(15000) -or $app.get_ExitCode() -ne 0) { throw "$Mode editor did not exit cleanly." }
        if (!$direct) {
            if (!$launcher.WaitForExit(15000) -or $launcher.get_ExitCode() -ne 0 -or (Test-Path -LiteralPath $session)) {
                throw "$Mode launcher did not clean up."
            }
            foreach ($child in $children) {
                if (Get-Process -Id $child.ProcessId -ErrorAction SilentlyContinue) { throw "$Mode left a child process behind." }
            }
        }
        return $sample
    } finally {
        if (!$launcher.HasExited) {
            $launcher.Kill($true)
            $null = $launcher.WaitForExit(10000)
        }
        if ($app -and !$direct) { $app.Dispose() }
        $launcher.Dispose()
    }
}

function Format-Ms([double] $Value) { $Value.ToString('F1', [Globalization.CultureInfo]::InvariantCulture) }

# Prime each path once; then rotate arm order so no mode is always first or last.
foreach ($mode in $arms) {
    Write-Host "Warming up $mode"
    $warmup = Measure-Startup $mode
    if ($warmup.failure) { Write-Warning "Experimental warm-up failed ($mode): $($warmup.failure)" }
}
$samples = [Collections.Generic.List[object]]::new()
for ($round = 0; $round -lt $repetitions; $round++) {
    $order = [string[]]$arms.Clone()
    if ($round % 2 -ne 0) { [Array]::Reverse($order) }
    for ($i = 0; $i -lt $order.Count; $i++) {
        $mode = $order[($i + $round) % $order.Count]
        $measurement = Measure-Startup $mode
        $row = [ordered]@{ round = $round + 1; mode = $mode }
        foreach ($key in $measurement.Keys) {
            $row[$key] = if ($key -eq 'failure') { $measurement[$key] } elseif ($null -ne $measurement[$key]) { Format-Ms $measurement[$key] } else { '' }
        }
        $samples.Add([pscustomobject]$row)
        if ($row.failure) { Write-Warning "Experimental startup $($round + 1)/${repetitions}: $mode failed: $($row.failure)"; continue }
        Write-Host "Startup $($round + 1)/${repetitions}: $mode $($row.startup_ms) ms; first=$($row.to_first_process_ms), dwarfs=$($row.dwarfs_to_next_ms), memfs=$($row.memfs_to_overlay_ms), overlay=$($row.overlay_to_app_ms), app=$($row.app_to_document_ms)"
    }
}
$result = [Collections.Generic.List[string]]::new()
$result.Add('## Windows startup benchmark (standard account, warmed caches)')
$result.Add('')
$result.Add('Launch request to visible Notepad++ window with the expected document loaded. Includes mount setup, excludes packaging, dependency installation, verification and shutdown. All modes use equivalent writable per-mode settings outside the image. First run per mode discarded. Each sample uses a new process; this is not cold-disk timing.')
$result.Add('')
$result.Add('| Launch mode | Passed / attempted | Median | Min–max |')
$result.Add('| --- | ---: | ---: | ---: |')
foreach ($mode in $arms) {
    $ordered = @($samples | Where-Object { $_.mode -eq $mode -and !$_.failure } |
        ForEach-Object { [double]::Parse($_.startup_ms, [Globalization.CultureInfo]::InvariantCulture) } | Sort-Object)
    $mid = [int][Math]::Floor($ordered.Count / 2)
    $median = if ($ordered.Count) { "$(Format-Ms $ordered[$mid]) ms" } else { '—' }
    $range = if ($ordered.Count) { "$(Format-Ms $ordered[0])–$(Format-Ms $ordered[-1]) ms" } else { '—' }
    $result.Add("| $mode | $($ordered.Count) / $repetitions | $median | $range |")
}
$result.Add('')
$result.Add('### Matched polling intervals (median milliseconds saved)')
$result.Add('')
$result.Add('Both launchers package the same DwarFS image and dependency bundle. Only the dependency polling interval and loop count differ; the nominal wait limit stays at 100 s. Positive values favor 10 ms. Each delta pairs the two arms in the same round.')
$result.Add('')
$result.Add('| Mode | Samples | Median saved | Min–max saved |')
$result.Add('| --- | ---: | ---: | ---: |')
foreach ($mode in $mountedModes) {
    $deltas = @(for ($i = 1; $i -le $repetitions; $i++) {
        $sameRound = $samples | Where-Object round -eq $i
        $slow = @($sameRound | Where-Object mode -eq $mode)
        $fast = @($sameRound | Where-Object mode -eq "$mode-10ms")
        if ($slow.Count -ne 1 -or $fast.Count -ne 1) { throw "Missing pair for $mode in round $i." }
        if ($fast[0].failure) { continue }
        [double]::Parse($slow[0].startup_ms, [Globalization.CultureInfo]::InvariantCulture) -
            [double]::Parse($fast[0].startup_ms, [Globalization.CultureInfo]::InvariantCulture)
    }) | Sort-Object
    $mid = [int][Math]::Floor($deltas.Count / 2)
    $median = if ($deltas.Count) { Format-Ms $deltas[$mid] } else { '—' }
    $range = if ($deltas.Count) { "$(Format-Ms $deltas[0]) to $(Format-Ms $deltas[-1])" } else { '—' }
    $result.Add("| $mode | $($deltas.Count) / $repetitions | $median | $range |")
    Write-Host "Polling comparison ${mode}: $median ms median saved (range $range; $($deltas.Count) / $repetitions pairs)"
}
$result.Add('')
$failed = @($samples | Where-Object failure)
if ($failed.Count) {
    $result.Add('### Experimental launch failures (not retried)')
    $result.Add('')
    foreach ($trial in $failed) { $result.Add("- Round $($trial.round), $($trial.mode): $($trial.failure)") }
    $result.Add('')
}
$result.Add('### Startup phases (median ms)')
$result.Add('')
$result.Add('Process creation timestamps split the critical path. A helper phase includes process creation, readiness polling and handoff until the next process is created; it is not isolated mount-service CPU time. Independent medians need not add to the total median.')
$result.Add('')
$phases = [ordered]@{
    to_first_process_ms = 'Launch to first process'
    dwarfs_to_next_ms = 'DwarFS to next'
    memfs_to_overlay_ms = 'MemFS to OverlayFS'
    overlay_to_app_ms = 'OverlayFS to app'
    app_to_document_ms = 'App to document'
}
$result.Add("| Mode | $($phases.Values -join ' | ') |")
$divider = $phases.Keys | ForEach-Object { '---:' }
$result.Add("| --- | $($divider -join ' | ') |")
foreach ($mode in $arms) {
    $rows = @($samples | Where-Object { $_.mode -eq $mode -and !$_.failure })
    $cells = foreach ($phase in $phases.Keys) {
        $sorted = @($rows | ForEach-Object { $_.$phase } | Where-Object { $_ -ne '' } |
            ForEach-Object { [double]::Parse($_, [Globalization.CultureInfo]::InvariantCulture) } | Sort-Object)
        if ($sorted.Count -eq 0) { '—' }
        elseif ($sorted.Count -ne $rows.Count) { throw "Missing $phase samples for $mode." }
        else { Format-Ms $sorted[[int][Math]::Floor($sorted.Count / 2)] }
    }
    if ($cells.Count -ne $phases.Count) { throw "Unexpected number of phase columns for $mode." }
    $result.Add("| $mode | $($cells -join ' | ') |")
}
$result.Add('')
$result.Add('<details><summary>Raw samples (ms)</summary>')
$result.Add('')
$result.Add('~~~csv')
foreach ($line in ($samples | ConvertTo-Csv -NoTypeInformation)) { $result.Add($line) }
$result.Add('~~~')
$result.Add('')
$result.Add('</details>')
$result | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
